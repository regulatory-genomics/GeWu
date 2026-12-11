import {expect, test} from '@playwright/test';
import {DatabaseSync} from 'node:sqlite';
import {join} from 'node:path';
import {startFixture, openPreview, reply} from './fixtures.mjs';

test('reopening either sidebar preserves room for the conversation', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  const column = () => page.locator('.workspace').evaluate(node => Number.parseFloat(getComputedStyle(node).gridTemplateColumns.split(' ')[1]));
  const drag = async (name, x) => {
    const box = await page.getByRole('separator', {name, exact:true}).boundingBox();
    await page.mouse.move(box.x+4, box.y+100);
    await page.mouse.down();
    await page.mouse.move(x, box.y+100, {steps:8});
    await page.mouse.up();
  };
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await page.getByRole('button', {name:'Show files', exact:true}).click();
    await expect.poll(async () => Math.round((await page.locator('#sidebar').boundingBox()).width)).toBe(240);
    await drag('Resize panels', 10);
    await expect.poll(column).toBe(320);
    await page.getByRole('button', {name:'Hide files', exact:true}).click();
    await expect(page.locator('#sidebar')).toBeHidden();
    await drag('Resize sessions sidebar', 1000);
    await expect.poll(async () => Math.round((await page.locator('#session-sidebar').boundingBox()).width)).toBe(560);
    await page.getByRole('button', {name:'Show files', exact:true}).click();
    await page.evaluate(() => Promise.all(document.getAnimations().map(animation => animation.finished.catch(() => {}))));
    await expect.poll(column).toBeGreaterThanOrEqual(319);
    expect(await page.evaluate(() => localStorage.getItem('gewu-gui-session-sidebar-width'))).toBe('560');
    expect(await page.evaluate(() => localStorage.getItem('gewu-gui-panel-width'))).toBe('840');
    await page.locator('[data-sessions-collapse]').click();
    await page.getByRole('separator', {name:'Resize panels', exact:true}).focus();
    await page.keyboard.press('ArrowLeft');
    await page.locator('#sessions-expand').click();
    await page.evaluate(() => Promise.all(document.getAnimations().map(animation => animation.finished.catch(() => {}))));
    await expect.poll(column).toBeGreaterThanOrEqual(319);
    await page.setViewportSize({width:1000,height:800});
    await expect.poll(column).toBeGreaterThanOrEqual(319);
  } finally { await fixture.close(); }
});

test('all windows reorder an accepted request before its response finishes', async ({page, context}) => {
  let release;
  const fixture = await startFixture({
    disabled:true,
    respond(_turn, response) {
      return new Promise(resolve => {
        release = () => {
          release = undefined;
          reply(response, 'Done');
          resolve();
        };
      });
    },
  });
  const db = new DatabaseSync(join(fixture.home, 'test.db'));
  db.exec('CREATE TABLE IF NOT EXISTS memory_messages (id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,content TEXT NOT NULL,created_at INTEGER DEFAULT (unixepoch()))');
  const insert = db.prepare('INSERT INTO memory_messages(session_id,content,created_at) VALUES (?,?,?)');
  for (const [id, time] of [['older',100], ['newer',200]]) {
    insert.run(id, JSON.stringify({role:'user',content:[{type:'text',text:id}]}), time);
  }
  db.close();
  const other = await context.newPage();
  const labels = browser => browser.locator('[data-session-workspace-group="cwd"] .session-label');
  try {
    for (const browser of [page, other]) {
      if (browser === other) {
        // Each window starts its own views here so both exercise History.
        const endpoint = await page.evaluate(async () => (await (await fetch('/api/config')).json()).server);
        await page.evaluate(key => localStorage.removeItem(key), `gewu-last-views.v2:${endpoint}`);
      }
      await browser.goto(fixture.url);
      await expect(browser.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
      await browser.getByRole('button', {name:'Session history', exact:true}).click();
      const dialog = browser.getByRole('dialog', {name:'Session history', exact:true});
      await expect(dialog).toBeVisible();
      await expect(dialog.locator('[data-session-reopen="older"]')).toHaveCount(1);
      await expect(dialog.locator('[data-session-reopen="newer"]')).toHaveCount(0);
      await expect(dialog.locator('[data-session-reopen="older"]')).toContainText('cwd');
      await browser.locator('[data-session-reopen="older"]').click();
      await expect(labels(browser)).toHaveText(['newer', 'older']);
      await expect(browser.locator('.session-row.busy')).toHaveCount(0);
    }
    await page.locator('.session-select').filter({hasText:'older'}).click();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('older');
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await prompt.fill('Continue this older conversation');
    await prompt.press('Enter');
    await expect(other.locator('.session-row.busy')).toHaveCount(1);
    await expect(labels(page)).toHaveText(['older', 'newer']);
    await expect(labels(other)).toHaveText(['older', 'newer']);
    await other.reload();
    await expect(other.locator('.session-row.busy')).toHaveCount(1);
    await expect(labels(other)).toHaveText(['older', 'newer']);
    release();
    for (const browser of [page, other]) {
      await expect(browser.locator('#transcript')).toContainText('Done');
      await expect(browser.locator('.session-row.busy')).toHaveCount(0);
      await expect(labels(browser)).toHaveText(['older', 'newer']);
    }
  } finally { release?.(); await other.close(); await fixture.close(); }
});

test('long groups count only their workspace and keep the older active session visible', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(prompt).toBeEnabled();
    // The history affordance sits beside Open workspace and opens the dialog.
    await expect(page.getByRole('button', {name:'Open workspace', exact:true})).toBeVisible();
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    const history = page.getByRole('dialog', {name:'Session history', exact:true});
    await expect(history).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(history).toBeHidden();
    let counter = 0;
    const saveConversation = async () => {
      await prompt.fill(`Conversation ${++counter}`);
      await prompt.press('Enter');
      await expect(page.locator('#transcript')).toContainText('No plugin tool selected.');
      await expect(page.locator('.session-row.active')).not.toHaveClass(/\bbusy\b/);
      await expect(prompt).toBeEnabled();
    };
    await saveConversation();
    const oldest = await page.locator('[data-session-tab]').first().getAttribute('data-session-tab');
    for (let i=1; i<10; i++) {
      await page.locator('[data-session-new-workspace="cwd"]').click();
      await expect(page.locator('[data-session-tab]')).toHaveCount(i+1);
      await saveConversation();
    }
    const cwd = page.locator('[data-session-workspace-group="cwd"]');
    const more = cwd.locator('[data-session-more]');
    await expect(more).toHaveText('Show 5 more');
    const contrast = await more.evaluate(button => {
      const luminance = color => color.match(/\d+/g).slice(0,3).map(Number).reduce((sum, channel, index) => {
        const value = channel/255;
        return sum + (value <= .04045 ? value/12.92 : ((value+.055)/1.055)**2.4)*[.2126,.7152,.0722][index];
      },0);
      return (luminance(getComputedStyle(button).color)+.05)
        / (luminance(getComputedStyle(button.closest('#session-sidebar')).backgroundColor)+.05);
    });
    expect(contrast).toBeGreaterThanOrEqual(4.5);
    await more.click();
    await cwd.locator(`[data-session-tab="${oldest}"]`).click();
    await cwd.locator('[data-session-less]').click();
    await expect(more).toHaveText('Show 4 more');
    await expect(cwd.locator('.session-row:visible')).toHaveCount(6);
    await expect(cwd.locator(`.session-row.active [data-session-tab="${oldest}"]`)).toBeVisible();
    for (let i=0; i<9; i++) {
      await page.locator('[data-session-new-workspace="other"]').click();
      await expect(page.locator('[data-session-tab]')).toHaveCount(11+i);
      await saveConversation();
    }
    await expect(more).toHaveText('Show 5 more');
    const other = page.locator('[data-session-workspace-group="other"]');
    await expect(other.locator('[data-session-more]')).toHaveText('Show 4 more');
    await expect(cwd.locator('.session-row:visible')).toHaveCount(5);
    await more.click();
    await page.reload();
    await expect(cwd.locator('.session-row:visible')).toHaveCount(10);
    await expect(other.locator('.session-row:visible')).toHaveCount(5);
    expect(fixture.requests).toHaveLength(19);
  } finally { await fixture.close(); }
});

test('session width survives drag, keyboard, reload and collapsed window resize', async ({page}) => {
  const fixture = await startFixture();
  try {
    await page.addInitScript(() => {
      if (!localStorage.getItem('sidebar-fixture-initialized')) {
        localStorage.setItem('gewu-gui-session-sidebar-width', 'NaN');
        localStorage.setItem('gewu-gui-session-visible-counts', '{"invalid":true}');
        localStorage.setItem('sidebar-fixture-initialized', 'yes');
      }
    });
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const handle = page.getByRole('separator', {name:'Resize sessions sidebar'});
    await expect(handle).toBeVisible();
    const host = page.locator('#session-sidebar');
    await expect.poll(async () => Math.round((await host.boundingBox()).width)).toBe(280);
    const box = await handle.boundingBox();
    await page.mouse.move(box.x+4, box.y+100);
    await page.mouse.down();
    await page.mouse.move(box.x+164, box.y+100, {steps:8});
    await page.mouse.up();
    const dragged = Math.round((await host.boundingBox()).width);
    expect(dragged).toBe(440);
    await handle.focus();
    await page.keyboard.press('ArrowLeft');
    await expect(handle).toHaveAttribute('aria-valuenow', String(dragged-24));
    await page.reload();
    await expect.poll(async () => Math.round((await host.boundingBox()).width)).toBe(dragged-24);
    await page.locator('[data-sessions-collapse]').click();
    await page.setViewportSize({width:1000,height:800});
    const column = () => page.locator('.workspace').evaluate(node => getComputedStyle(node).gridTemplateColumns.split(' ')[0]);
    await expect.poll(column).toBe('0px');
    await expect(handle).toBeHidden();
    await page.locator('#sessions-expand').click();
    await expect.poll(async () => Number.parseFloat(await column())).toBe(dragged-24);
    expect((await page.locator('#transcript').boundingBox()).width).toBeGreaterThanOrEqual(319);
    await page.screenshot({path:test.info().outputPath('session-sidebar-1000.png')});
  } finally { await fixture.close(); }
});

test('the visible right dock constrains the sidebar and canvas focus hides its handle', async ({page}) => {
  const fixture = await startFixture();
  try {
    await page.setViewportSize({width:1440,height:900});
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button', {name:'Open…', exact:true}).click();
    await expect(page.frameLocator('iframe[title="Demo View"]').getByRole('heading')).toHaveText('GeWu connected');
    const rightWidth = await page.locator('#app').evaluate(app => Number.parseFloat(app.style.getPropertyValue('--panel-width')));
    await expect.poll(async () => Math.round((await page.locator('#sidebar').boundingBox()).width)).toBe(rightWidth);
    const handle = page.getByRole('separator', {name:'Resize sessions sidebar'});
    const box = await handle.boundingBox();
    await page.mouse.move(box.x+4, box.y+100);
    await page.mouse.down();
    await page.mouse.move(box.x+1000, box.y+100, {steps:8});
    await page.mouse.up();
    expect(Math.round((await page.locator('#session-sidebar').boundingBox()).width)).toBe(Math.min(560, 1440-rightWidth-320));
    expect((await page.locator('#transcript').boundingBox()).width).toBeGreaterThanOrEqual(319);
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await prompt.fill('Keep my canvas draft');
    await page.getByRole('button', {name:'Expand editor', exact:true}).click();
    await expect(handle).toBeHidden();
    await page.getByRole('button', {name:'Restore layout', exact:true}).click();
    await expect(handle).toBeVisible();
    await expect(prompt).toHaveValue('Keep my canvas draft');
  } finally { await fixture.close(); }
});

test('the session resizer stays out of narrow-screen overlays', async ({page}) => {
  const fixture = await startFixture();
  try {
    await page.setViewportSize({width:390,height:844});
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await page.locator('#sessions-expand').click();
    await expect(page.getByRole('separator', {name:'Resize sessions sidebar'})).toBeHidden();
    await expect(page.locator('[data-session-new-workspace="cwd"]')).toBeVisible();
    await page.screenshot({path:test.info().outputPath('session-sidebar-mobile.png')});
    await page.locator('[data-sessions-collapse]').click();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeVisible();
  } finally { await fixture.close(); }
});
