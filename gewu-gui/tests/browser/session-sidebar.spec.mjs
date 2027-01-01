import {expect, test} from '@playwright/test';
import {DatabaseSync} from 'node:sqlite';
import {join} from 'node:path';
import {startFixture, openPreview, reply} from './fixtures.mjs';

test('floating panel controls mirror one another', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await page.locator('[data-sessions-collapse]').click();
    await expect(page.locator('#sessions-expand')).toBeVisible();
    await expect(page.locator('#files-expand')).toBeVisible();
    await page.evaluate(() => Promise.all(document.getAnimations().map(animation => animation.finished.catch(() => {}))));
    const geometry = () => page.evaluate(() => {
      const rect = selector => {
        const box = document.querySelector(selector).getBoundingClientRect();
        return {left:box.left,right:box.right,top:box.top,width:box.width,height:box.height};
      };
      const icon = selector => {
        const box = document.querySelector(`${selector} svg`).getBoundingClientRect();
        return {x:box.x+box.width/2,y:box.y+box.height/2,width:box.width,height:box.height};
      };
      return {left:rect('#sessions-expand'),right:rect('#files-expand'),leftIcon:icon('#sessions-expand'),rightIcon:icon('#files-expand'),viewport:window.innerWidth};
    });
    const before = await geometry();
    expect(before.left.width).toBe(28);
    expect(before.left.height).toBe(28);
    expect(before.right.width).toBe(before.left.width);
    expect(before.right.height).toBe(before.left.height);
    expect(before.right.top).toBe(before.left.top);
    expect(before.left.left).toBe(8);
    expect(before.right.right).toBe(before.viewport-8);
    expect(before.leftIcon.y).toBe(before.rightIcon.y);
    expect(before.leftIcon.x+before.rightIcon.x).toBe(before.viewport);
    expect(before.leftIcon.width).toBe(20);
    expect(before.rightIcon.width).toBe(before.leftIcon.width);
    expect(before.rightIcon.height).toBe(before.leftIcon.height);
    const rightBorder = await page.locator('#files-expand').evaluate(node => getComputedStyle(node).borderTopWidth);
    expect(rightBorder).toBe('0px');
    await page.locator('#sessions-expand').hover();
    expect(await geometry()).toEqual(before);
    const hoverColors = async selector => {
      await page.locator(selector).hover();
      await page.evaluate(() => Promise.all(document.getAnimations().map(animation => animation.finished.catch(() => {}))));
      return page.locator(selector).evaluate(node => {
        const style = getComputedStyle(node);
        return {color:style.color,background:style.backgroundColor};
      });
    };
    expect(await hoverColors('#files-expand')).toEqual(await hoverColors('#sessions-expand'));
    await expect(page.locator('#files-expand .floating-tip')).toHaveCount(0);
    await page.locator('#sessions-expand').click();
    await page.locator('#files-expand').click();
    for (const selector of ['[data-sessions-collapse] svg', '[data-sidebar-collapse] svg']) {
      const size = await page.locator(selector).evaluate(node => node.getBoundingClientRect().width);
      expect(size).toBeCloseTo(20, 3);
    }
    expect(await hoverColors('[data-sidebar-collapse]')).toEqual(await hoverColors('[data-sessions-collapse]'));
  } finally { await fixture.close(); }
});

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
  db.exec('PRAGMA busy_timeout = 10000');
  db.exec('CREATE TABLE IF NOT EXISTS memory_messages (id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,content TEXT NOT NULL,created_at INTEGER DEFAULT (unixepoch()))');
  const insert = db.prepare('INSERT INTO memory_messages(session_id,content,created_at) VALUES (?,?,?)');
  for (const [id, time] of [['older',100], ['newer',200]]) {
    insert.run(id, JSON.stringify({role:'user',content:[{type:'text',text:id}]}), time);
  }
  db.close();
  const other = await context.newPage();
  const labels = browser => browser.locator('[data-session-workspace-group="cwd"] .session-label');
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    const dialog = page.getByRole('dialog', {name:'Session history', exact:true});
    await expect(dialog).toBeVisible();
    await expect(dialog.locator('[data-session-reopen="older"]')).toHaveCount(1);
    await expect(dialog.locator('[data-session-reopen="newer"]')).toHaveCount(0);
    await expect(dialog.locator('[data-session-reopen="older"]')).toContainText('cwd');
    await page.locator('[data-session-reopen="older"]').click();
    await expect(labels(page)).toHaveText(['newer', 'older']);
    await expect(page.locator('.session-row.busy')).toHaveCount(0);

    // The other window adopts the shared views instead of opening its own.
    await other.goto(fixture.url);
    await expect(other.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(labels(other)).toHaveText(['newer', 'older']);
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
    await page.goto(fixture.url);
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
    await expect(cwd.locator('.session-row:visible')).toHaveCount(10);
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
    await page.goto(fixture.url);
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
