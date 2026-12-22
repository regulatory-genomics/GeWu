import {expect, test} from '@playwright/test';
import {DatabaseSync} from 'node:sqlite';
import {join} from 'node:path';
import {closeSession, startFixture, reply} from './fixtures.mjs';
const isTitle = turn => turn.messages.some(m => m.role==='user' && JSON.stringify(m.content).includes('Generate a concise, single-line task title'));

function savedMessages(home) {
  const db = new DatabaseSync(join(home, 'test.db'), {readOnly:true});
  try {
    db.exec('PRAGMA busy_timeout = 10000');
    return db.prepare('SELECT id,session_id,content,created_at FROM memory_messages ORDER BY id').all();
  }
  finally { db.close(); }
}

test('a late title survives a newer turn without replacing the transcript or draft', async ({page}) => {
  let releaseTitle;
  const fixture = await startFixture({
    disabled:true, titleModel:null,
    respond(turn, response) {
      if (isTitle(turn)) return new Promise(resolve => {
        releaseTitle = () => { releaseTitle = undefined; reply(response, '{"title":"Session navigation"}'); resolve(); };
      });
      reply(response, 'Normal answer');
    },
  });
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(prompt).toBeEnabled();
    await prompt.fill('Improve my daily conversation navigation');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Normal answer');
    await expect.poll(() => fixture.requests.filter(isTitle).length).toBe(1);
    await expect(prompt).toBeEnabled();
    await prompt.fill('Continue with a second request');
    await prompt.press('Enter');
    await expect(page.locator('#transcript .block.assistant')).toHaveCount(2);
    await expect(page.locator('.session-row.active')).not.toHaveClass(/\bbusy\b/);
    await expect(prompt).toBeEnabled();
    await prompt.fill('An unfinished draft must stay here');
    const before = savedMessages(fixture.home);
    const selected = await page.locator('.session-row.active [data-session-tab]').getAttribute('data-session-tab');
    await page.locator('#transcript').evaluate(node => {
      const marker = document.createElement('span'); marker.id='transcript-preservation-marker'; node.append(marker);
    });
    await page.locator('.session-row.active [data-session-menu]').click();
    await expect(page.locator('#session-menu')).toBeVisible();
    releaseTitle();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Session navigation');
    await expect(page.locator('#session-menu')).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.locator('#transcript-preservation-marker')).toBeAttached();
    await expect(prompt).toHaveValue('An unfinished draft must stay here');
    await expect(page.locator('.session-row.active [data-session-tab]')).toHaveAttribute('data-session-tab', selected);
    expect(savedMessages(fixture.home)).toEqual(before);
    expect(fixture.requests.filter(isTitle)).toHaveLength(1);
    await page.screenshot({path:test.info().outputPath('session-ux-1440.png')});
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Session navigation');
    expect(savedMessages(fixture.home)).toEqual(before);
    await closeSession(page);
    await expect(page.locator('.session-row.active .session-label')).toHaveText('new');
    expect(savedMessages(fixture.home)).toEqual(before);
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('new');
    expect(fixture.requests).toHaveLength(3);
  } finally { releaseTitle?.(); await fixture.close(); }
});

test('off keeps prompt labels and makes no title calls', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off'});
  try {
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(prompt).toBeEnabled();
    await prompt.fill('Keep the existing prompt label');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('No plugin tool selected.');
    await expect(page.locator('.session-row.active')).not.toHaveClass(/\bbusy\b/);
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Keep the existing prompt label');
    expect(fixture.requests.filter(isTitle)).toHaveLength(0);
  } finally { await fixture.close(); }
});
