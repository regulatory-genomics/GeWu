import {expect, test} from '@playwright/test';
import {DatabaseSync} from 'node:sqlite';
import {join} from 'node:path';
import {once} from 'node:events';
import {mkdir} from 'node:fs/promises';
import {closeSession, startFixture, reply} from './fixtures.mjs';

function saved(home) {
  const db = new DatabaseSync(join(home, 'test.db'), {readOnly:true});
  try {
    db.exec('PRAGMA busy_timeout = 10000');
    return db.prepare('SELECT session_id,content,created_at FROM memory_messages ORDER BY id').all();
  }
  finally { db.close(); }
}

async function ask(page, text) {
  const prompt = page.getByRole('textbox', {name:'Message', exact:true});
  await expect(prompt).toBeEnabled();
  await prompt.fill(text);
  await prompt.press('Enter');
  await expect(page.locator('#transcript')).toContainText('Normal answer');
  await expect(page.locator('.session-row.active')).not.toHaveClass(/\bbusy\b/);
}

async function serverBusy(page, id) {
  const endpoint = await page.evaluate(async () => (await (await fetch('/api/config')).json()).server);
  const socket = new WebSocket(endpoint);
  try {
    await once(socket, 'open', {signal:AbortSignal.timeout(5000)});
    const response = once(socket, 'message', {signal:AbortSignal.timeout(5000)});
    socket.send(JSON.stringify({id:1, op:'usage', session_id:id}));
    const [event] = await response;
    const frame = JSON.parse(event.data);
    expect(frame.type).toBe('usage');
    return frame.busy;
  } finally { socket.close(); }
}

test('Close survives reload without deleting history and reopens the same workspace', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'Keep this conversation');
    const before = saved(fixture.home);
    await closeSession(page);
    await expect(page.locator('[data-session-workspace-group="other"] .session-row')).toHaveCount(0);
    expect(saved(fixture.home)).toEqual(before);
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row')).toHaveCount(0);
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await page.locator(`[data-session-reopen="${before[0].session_id}"]`).click();
    await expect(page.locator('#transcript')).toContainText('Keep this conversation');
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await expect(page.getByRole('dialog', {name:'Session history', exact:true})).toBeVisible();
    await expect(page.locator(`[data-session-reopen="${before[0].session_id}"]`)).toHaveCount(0);
    await page.keyboard.press('Escape');
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('Keep this conversation');
    expect(saved(fixture.home)).toEqual(before);
  } finally { await fixture.close(); }
});

test('closing a workspace keeps it closed across reloads until a session reopens it', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'Workspace to close');
    const before = saved(fixture.home);
    const other = page.locator('[data-session-workspace-group="other"]');
    await page.locator('[data-session-workspace-menu="other"]').click();
    await page.getByRole('menuitem', {name:'Close', exact:true}).click();
    await expect(other).toHaveCount(0);
    // The close is stored on the server, so a reload does not restore it.
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('connected');
    await expect(page.locator('[data-session-workspace-group="other"]')).toHaveCount(0);
    await expect(page.locator('[data-session-workspace-group="cwd"]')).toHaveCount(1);
    expect(saved(fixture.home)).toEqual(before);
    // Reopening its conversation offers the workspace again.
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await page.locator(`[data-session-reopen="${before[0].session_id}"]`).click();
    await expect(page.locator('#transcript')).toContainText('Workspace to close');
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await page.reload();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row')).toHaveCount(1);
  } finally { await fixture.close(); }
});

test('a new browser tab reopens the last window\'s tabs and workspaces', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'First window conversation');
    const tabs = await page.locator('[data-session-tab]').count();
    const reopened = await page.context().newPage();
    try {
      await reopened.goto(fixture.url);
      await expect(reopened.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
      await expect(reopened.locator('[data-session-tab]')).toHaveCount(tabs);
      await expect(reopened.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
      await expect(reopened.locator('#transcript')).toContainText('First window conversation');
    } finally { await reopened.close(); }
  } finally { await fixture.close(); }
});

test('this tab\'s own views win over the window snapshot', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off'});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    // Another window's leftover snapshot must not replace this tab's views.
    const key = await page.evaluate(async () => (await (await fetch('/api/config')).json()).views_key);
    await page.evaluate(key => {
      localStorage.setItem(`gewu-last-views.v2:${key}`, JSON.stringify({
        tabs:[{session_id:null, workspace:'cwd'}], active:0,
      }));
    }, key);
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
  } finally { await fixture.close(); }
});

test('Delete confirms once and then removes the conversation for good', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'Delete this conversation');
    const before = saved(fixture.home);
    const id = before.at(-1).session_id;
    const menu = page.locator('#session-menu');
    const dialog = page.locator('#delete-dialog');
    await page.locator('.session-row.active [data-session-menu]').click();
    await expect(menu.getByRole('menuitem', {name:'Delete', exact:true})).toBeVisible();
    await menu.getByRole('menuitem', {name:'Delete', exact:true}).click();
    await expect(dialog).toBeVisible();
    await expect(dialog).toContainText('Delete this conversation');
    await dialog.getByRole('button', {name:'Cancel', exact:true}).click();
    await expect(dialog).toBeHidden();
    expect(saved(fixture.home)).toEqual(before);
    await expect(page.locator('[data-session-workspace-group="other"] .session-row')).toHaveCount(1);
    await page.locator('.session-row.active [data-session-menu]').click();
    await menu.getByRole('menuitem', {name:'Delete', exact:true}).click();
    await dialog.getByRole('button', {name:'Delete', exact:true}).click();
    await expect(dialog).toBeHidden();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row')).toHaveCount(0);
    await expect.poll(() => saved(fixture.home).some(row => row.session_id === id)).toBe(false);
    const history = page.locator('#session-history');
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await expect(history).toBeVisible();
    await expect(page.locator(`[data-session-reopen="${id}"]`)).toHaveCount(0);
    await history.getByRole('button', {name:'Close session history', exact:true}).click();
    await expect(history).toBeHidden();
    // A workspace header reuses the shared menu but offers Close only.
    await page.locator('[data-session-workspace-menu]').first().click();
    const workspaceMenu = page.locator('#session-menu');
    await expect(workspaceMenu).toBeVisible();
    await expect(workspaceMenu.getByRole('menuitem', {name:'Delete', exact:true})).toBeHidden();
    await expect(workspaceMenu.getByRole('menuitem', {name:'Close', exact:true})).toBeVisible();
    await page.keyboard.press('Escape');
  } finally { await fixture.close(); }
});

test('Fork creates an independent persistent conversation', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await ask(page, 'Original conversation');
    const source = saved(fixture.home).at(-1).session_id;
    await page.locator('.session-row.active [data-session-menu]').click();
    await page.locator('#session-menu').getByRole('menuitem', {name:'Fork session', exact:true}).click();
    await expect(page.locator('.session-row.active .session-label')).toContainText('Fork of');
    await expect(page.locator('[data-session-tab]')).toHaveCount(2);
    const fork = saved(fixture.home).find(row => row.session_id !== source).session_id;
    await ask(page, 'Fork-only message');
    await page.getByRole('button', {name:'Original conversation', exact:true}).click();
    await expect(page.locator('#transcript')).toContainText('Original conversation');
    await expect(page.locator('#transcript')).not.toContainText('Fork-only message');
    await page.reload();
    await expect(page.locator('[data-session-tab]')).toHaveCount(2);
    await page.locator('.session-label').filter({hasText:'Fork of'}).click();
    await expect(page.locator('#transcript')).toContainText('Fork-only message');
    expect(saved(fixture.home).some(row => row.session_id === fork)).toBe(true);
  } finally { await fixture.close(); }
});

test('reload restores the active view and a new browser tab keeps it', async ({page, context}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await ask(page, 'First conversation');
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'Second conversation');
    await page.locator('[data-session-workspace-group="cwd"] [data-session-tab]').click();
    await expect(page.locator('#transcript')).toContainText('First conversation');
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('First conversation');
    await expect(page.locator('[data-session-tab]')).toHaveCount(2);
    const other = await context.newPage();
    try {
      await other.goto(fixture.url);
      await expect(other.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
      await expect(other.locator('[data-session-tab]')).toHaveCount(2);
      await expect(other.locator('#transcript')).toContainText('First conversation');
      await expect(other.locator('[data-session-workspace-group="cwd"] .session-row.active')).toHaveCount(1);
      await expect(other.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(0);
    } finally { await other.close(); }
  } finally { await fixture.close(); }
});

test('open views are shared live between windows', async ({page, context}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await ask(page, 'Shared conversation');
    const id = saved(fixture.home).at(-1).session_id;
    const other = await context.newPage();
    try {
      // A window that remembers nothing adopts the shared view.
      await other.goto(fixture.url);
      await expect(other.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
      await expect(other.locator('#transcript')).toContainText('Shared conversation');

      // Closing it here closes it in the first window too.
      await closeSession(other, '.session-row.active');
      await expect(other.locator('#transcript')).not.toContainText('Shared conversation');
      await expect(page.locator('#transcript')).not.toContainText('Shared conversation');

      // Reopening from History in either window reopens it in both.
      await expect(other.getByRole('button', {name:'Session history', exact:true})).toBeEnabled();
      await expect(page.getByRole('button', {name:'Session history', exact:true})).toBeEnabled();
      await other.getByRole('button', {name:'Session history', exact:true}).click();
      await other.locator(`[data-session-reopen="${id}"]`).click();
      await expect(other.locator('#transcript')).toContainText('Shared conversation');
      await expect(page.locator('#transcript')).toContainText('Shared conversation');

      // A blank draft belongs to one window, is not shared, and survives that
      // window's reload even though the shared set is in charge.
      await page.locator('[data-session-new-workspace="other"]').click();
      await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
      await expect(other.locator('[data-session-workspace-group="other"] .session-row')).toHaveCount(0);
      await page.reload();
      await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
      await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
      await expect(page.locator('#transcript')).not.toContainText('Shared conversation');
      // The shared session view plus this window's two drafts.
      await expect(page.locator('[data-session-tab]')).toHaveCount(3);
    } finally { await other.close(); }
  } finally { await fixture.close(); }
});

test('closing an unread restored view still stops its running turn', async ({page}) => {
  let release;
  const fixture = await startFixture({disabled:true, titleModel:'off', respond(turn,res) {
    if (JSON.stringify(turn.messages).includes('Slow pending turn')) {
      return new Promise(resolve => { release = () => { release=undefined; reply(res,'Late answer'); resolve(); }; });
    }
    reply(res,'Normal answer');
  }});
  try {
    await page.goto(fixture.url);
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(prompt).toBeEnabled();
    await prompt.fill('Slow pending turn');
    await prompt.press('Enter');
    await expect.poll(() => Boolean(release)).toBe(true);
    const id = saved(fixture.home)[0].session_id;
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'Keep the alternate view');
    await page.reload();
    await expect(prompt).toBeEnabled();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    expect(await serverBusy(page, id)).toBe(true);
    await closeSession(page, '[data-session-workspace-group="cwd"] .session-row');
    await expect(page.locator('[data-session-workspace-group="cwd"] .session-row')).toHaveCount(0);
    expect(await serverBusy(page, id)).toBe(false);
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await page.locator(`[data-session-reopen="${id}"]`).click();
    await expect(page.locator('.session-row.active')).not.toHaveClass(/\bbusy\b/);
  } finally { release?.(); await fixture.close(); }
});

test('header creation, incremental reveal and reclick-to-compact share one group state', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off', respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    const group = page.locator('[data-session-workspace-group="cwd"]');
    await expect(group.locator('.session-workspace-header [data-session-new-workspace]')).toBeVisible();
    for (let i=0; i<7; i++) {
      if (i) await group.locator('[data-session-new-workspace]').click();
      await expect(group.locator('[data-session-tab]')).toHaveCount(i+1);
      await ask(page, `Conversation ${i}`);
    }
    // One page holds five rows; one click on the more button reveals every
    // remaining row, and clicking the active session keeps them open.
    await expect(group.locator('.session-row:visible')).toHaveCount(5);
    await group.locator('[data-session-more]').click();
    await expect(group.locator('.session-row:visible')).toHaveCount(7);
    const oldest = group.locator('[data-session-tab]').last();
    await oldest.click();
    await expect(page.locator('#transcript')).toContainText('Conversation 0');
    await group.locator('.session-row.active [data-session-tab]').click();
    await expect(group.locator('.session-row:visible')).toHaveCount(7);
    await expect(group.locator('.session-row.active')).toBeVisible();
    await group.locator('[data-session-less]').click();
    await expect(group.locator('.session-row:visible')).toHaveCount(6);
    await page.reload();
    // The compacted one-page fold survives the reload: the rest of the group
    // is still behind Show more. (The reload can reorder rows by recent
    // activity, so assert the fold rather than a row count.)
    await group.locator('[data-session-more]').click();
    await expect(group.locator('.session-row:visible')).toHaveCount(7);
  } finally { await fixture.close(); }
});

async function rename(page, target, name, keyboard = false) {
  if (keyboard) {
    await target.focus();
    await page.keyboard.press('Shift+F10');
  } else await target.click({button:'right'});
  await page.getByRole('menuitem', {name:'Rename', exact:true}).click();
  const dialog = page.getByRole('dialog', {name:/Rename/});
  await dialog.getByRole('textbox', {name:'Name', exact:true}).fill(name);
  await dialog.getByRole('button', {name:'Save', exact:true}).click();
  await expect(dialog).toBeHidden();
}

test('workspace and empty-session names persist without changing identity or adding messages', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off'});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const group = page.locator('[data-session-workspace-group="cwd"]');
    const path = await group.locator('[data-session-new-path]').getAttribute('data-session-new-path');
    await rename(page, group.locator('[data-session-workspace-toggle]'), '研究 <workspace> & 🧬', true);
    await expect(group.locator('strong')).toHaveText('研究 <workspace> & 🧬');
    await rename(page, group.locator('.session-row.active [data-session-tab]'), 'Empty <session> 🧬');
    await expect(group.locator('.session-label')).toHaveText('Empty <session> 🧬');
    expect(saved(fixture.home)).toEqual([]);
    await fixture.restart();
    await page.reload();
    await expect(group.locator('strong')).toHaveText('研究 <workspace> & 🧬');
    await expect(group.locator('.session-label')).toHaveText('Empty <session> 🧬');
    expect(await group.locator('[data-session-new-path]').getAttribute('data-session-new-path')).toBe(path);
    expect(saved(fixture.home)).toEqual([]);
  } finally { await fixture.close(); }
});

test('open views follow the session store across server and GUI restarts', async ({page}) => {
  const fixture = await startFixture({disabled:true, respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await ask(page, 'First conversation');
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await ask(page, 'Second conversation');
    await expect(page.locator('[data-session-tab]')).toHaveCount(2);

    // The GUI and the server come back on fresh ports; only the database is
    // the same. The open set belongs to that database, not to a port.
    await fixture.restart({newUpstream:true});
    // Prove the set comes from the GUI's memory, not from this browser.
    await page.evaluate(() => { localStorage.clear(); sessionStorage.clear(); });
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const tabs = page.locator('[data-session-tab]');
    await expect(tabs).toHaveCount(2);
    await tabs.nth(0).click();
    await expect(page.locator('#transcript')).toContainText('First conversation');
    await tabs.nth(1).click();
    await expect(page.locator('#transcript')).toContainText('Second conversation');
  } finally { await fixture.close(); }
});

test('default-model titles do not override manual rename or touch transcript and draft', async ({page}) => {
  let release;
  const fixture = await startFixture({disabled:true, titleModel:null, respond(turn,res) {
    if (turn.messages.some(m => m.role==='system' && String(m.content).startsWith('Name this conversation'))) {
      return new Promise(resolve => { release = () => { release=undefined; reply(res,'Automatic title'); resolve(); }; });
    }
    reply(res,'Normal answer');
  }});
  try {
    await page.goto(fixture.url);
    await ask(page, 'Opening prompt for automatic naming');
    await expect.poll(() => Boolean(release)).toBe(true);
    expect(fixture.requests.map(x => x.model)).toEqual(['fixture','fixture']);
    const before = saved(fixture.home);
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await prompt.fill('Preserve this draft');
    await rename(page, page.locator('.session-row.active [data-session-tab]'), 'My manual title');
    release();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('My manual title');
    await expect(prompt).toHaveValue('Preserve this draft');
    expect(saved(fixture.home)).toEqual(before);
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('My manual title');
    expect(saved(fixture.home)).toEqual(before);
  } finally { release?.(); await fixture.close(); }
});

test('shared menus support keyboard dismissal and rename validation without losing focus', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const row = page.locator('.session-row.active [data-session-tab]');
    await page.locator('.session-row.active [data-session-menu]').click();
    const menu = page.getByRole('menu', {name:'Session actions', exact:true});
    await expect(menu).toBeVisible();
    await expect(menu.getByRole('menuitem', {name:'Rename', exact:true})).toBeFocused();
    await page.keyboard.press('Enter');
    const dialog = page.getByRole('dialog', {name:'Rename session', exact:true});
    await dialog.getByRole('textbox', {name:'Name', exact:true}).fill('界'.repeat(81));
    await dialog.getByRole('button', {name:'Save', exact:true}).click();
    await expect(dialog.getByRole('alert')).toContainText('1–80');
    await expect(dialog).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(dialog).toBeHidden();
    await expect(row).toBeFocused();
    await row.click({button:'right'});
    await expect(menu).toBeVisible();
    await page.keyboard.press('ArrowDown');
    await expect(menu.getByRole('menuitem', {name:'Close', exact:true})).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(menu).toBeHidden();
    await expect(row).toBeFocused();
  } finally { await fixture.close(); }
});

test('an unavailable default title provider keeps the opening prompt and is not retried', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:null, respond(turn,res) {
    if (turn.messages.some(m => m.role==='system' && String(m.content).startsWith('Name this conversation'))) {
      res.writeHead(400, {'content-type':'application/json'}).end(JSON.stringify({error:{message:'Title unavailable'}}));
    } else reply(res,'Normal answer');
  }});
  try {
    await page.goto(fixture.url);
    await ask(page, 'Keep the opening prompt as fallback');
    await expect.poll(() => fixture.requests.length).toBe(2);
    await ask(page, 'Second request');
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Keep the opening prompt as fallback');
    expect(fixture.requests).toHaveLength(3);
  } finally { await fixture.close(); }
});

function seed(home, id, text, time, corrupt = false) {
  const db = new DatabaseSync(join(home, 'test.db'));
  try {
    db.exec('PRAGMA busy_timeout = 10000');
    db.exec('CREATE TABLE IF NOT EXISTS memory_messages (id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,content TEXT NOT NULL,created_at INTEGER DEFAULT (unixepoch()))');
    db.prepare('INSERT INTO memory_messages(session_id,content,created_at) VALUES (?,?,?)')
      .run(id, corrupt ? 'not json' : JSON.stringify({role:'user',content:[{type:'text',text}]}), time);
  } finally { db.close(); }
}

function seedMessages(home, id, messages) {
  const db = new DatabaseSync(join(home, 'test.db'));
  try {
    db.exec('PRAGMA busy_timeout = 10000');
    db.exec('CREATE TABLE IF NOT EXISTS memory_messages (id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,content TEXT NOT NULL,created_at INTEGER DEFAULT (unixepoch()))');
    const insert = db.prepare('INSERT INTO memory_messages(session_id,content,created_at) VALUES (?,?,?)');
    messages.forEach((message, index) => insert.run(id, JSON.stringify(message), 100 + index));
  } finally { db.close(); }
}

test('reverting a prompt that carries an attachment keeps the earlier turns', async ({page}) => {
  // A prompt with a file or image renders as a media block. It is still one
  // stored user turn, so reverting it must cut at that turn and not one
  // earlier (#44).
  const fixture = await startFixture({disabled:true});
  try {
    seedMessages(fixture.home, 'media-revert', [
      {role:'user', content:[{type:'text', text:'Keep the opening prompt'}]},
      {role:'user', content:[
        {type:'text', text:'Drop the attached figure'},
        {type:'image', mime_type:'image/png', data:'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=='},
      ]},
    ]);
    await page.goto(fixture.url);
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(prompt).toBeEnabled();
    await expect(page.locator('.block.user')).toHaveCount(2);

    // Reverting must keep any draft the composer already holds, below the
    // message it hands back for editing.
    await prompt.fill('Keep my draft');
    await page.locator('.block.user .message-menu-trigger').nth(1).click();
    await page.getByRole('menuitem', {name:'Revert chat', exact:true}).click();

    await expect(page.locator('.block.user')).toHaveCount(1);
    await expect(page.locator('#transcript')).toContainText('Keep the opening prompt');
    await expect(page.locator('#transcript')).not.toContainText('Drop the attached figure');
    await expect(prompt).toHaveValue('Drop the attached figure\n\nKeep my draft');
  } finally { await fixture.close(); }
});

test('stopping before any output returns the prompt and queued messages to the composer', async ({page}) => {
  let release;
  const gate = new Promise(resolve => { release = resolve; });
  let turns = 0;
  const fixture = await startFixture({disabled:true, async respond(_turn, res) {
    turns++;
    if (turns === 1) {
      await gate;
      // The interrupted ask may already have been aborted; do not write to
      // a destroyed response from the fixture proxy.
      if (!res.destroyed && !res.writableEnded) reply(res, 'Answer after release');
      return;
    }
    reply(res, 'Follow-up answer');
  }});
  try {
    await page.goto(fixture.url);
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');

    await prompt.fill('Canceled prompt');
    await prompt.press('Enter');
    await expect(page.locator('.block.user')).toContainText('Canceled prompt');

    // A second submit while the turn runs is queued until ingestion.
    await prompt.fill('Queued prompt');
    await prompt.press('Enter');
    await expect(page.locator('.queue-status')).toBeVisible();

    await page.getByRole('button', {name:'Interrupt', exact:true}).click();

    // Both prompts come back above the empty draft, in transcript order.
    await expect(prompt).toHaveValue('Canceled prompt\n\nQueued prompt');
    await expect(page.locator('.block.user')).toHaveCount(0);
  } finally { release(); await fixture.close(); }
});

test('large remembered view sets survive reload without putting state in the socket URL', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    const root = join(fixture.root, ...Array.from({length:5}, (_,i) => `folder-${i}-`.padEnd(90,'a')));
    await mkdir(root, {recursive:true});
    seed(fixture.home, 'restore-active', 'Saved current conversation', 200);
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const key = await page.evaluate(async () => (await (await fetch('/api/config')).json()).views_key);
    await page.addInitScript(({key,root}) => {
      if (sessionStorage.getItem('restore-regression-seeded')) return;
      sessionStorage.setItem('restore-regression-seeded','true');
      sessionStorage.setItem(`gewu-open-views.v2:${key}`, JSON.stringify({
        tabs:Array.from({length:131}, (_,i) => ({session_id:i ? null : 'restore-active',workspace:i ? `runtime:${root}` : 'cwd'})), active:0,
      }));
    }, {key,root});
    const connected = page.waitForEvent('websocket');
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('[data-session-tab]')).toHaveCount(131);
    expect(new URL((await connected).url()).search).toBe('');
    await page.reload();
    await expect(page.locator('[data-session-tab]')).toHaveCount(131);
  } finally { await fixture.close(); }
});

test('a saved session with a long valid ID survives reload', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    seed(fixture.home, 'valid-client-session-'.padEnd(257,'x'), 'Long ID conversation', 200);
    await page.goto(fixture.url);
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Long ID conversation');
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Long ID conversation');
  } finally { await fixture.close(); }
});

test('invalid restore data falls back to a usable view and replaces the poisoned state', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const key = await page.evaluate(async () => (await (await fetch('/api/config')).json()).views_key);
    await page.addInitScript(key => {
      if (sessionStorage.getItem('restore-regression-seeded')) return;
      sessionStorage.setItem('restore-regression-seeded','true');
      sessionStorage.setItem(`gewu-open-views.v2:${key}`, JSON.stringify({
        tabs:[{session_id:null,workspace:'x'.repeat(4 * 1024 * 1024)}], active:0,
      }));
    }, key);
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('#alerts')).toContainText('Could not restore open views');
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('#alerts')).not.toContainText('Could not restore open views');
  } finally { await fixture.close(); }
});

test('an unreadable newest session does not block healthy history or overwrite the bad record', async ({page}) => {
  const fixture = await startFixture({disabled:true, respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    seed(fixture.home, 'healthy', 'Healthy conversation', 100);
    seed(fixture.home, 'corrupt-newest', '', 200, true);
    const before = saved(fixture.home);
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('#transcript')).toContainText('could not load session');
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await page.locator('[data-session-reopen="healthy"]').click();
    await expect(page.locator('#transcript')).toContainText('Healthy conversation');
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await page.locator('[data-session-reopen="corrupt-newest"]').click();
    await expect(page.locator('#transcript')).toContainText('could not load session');
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    expect(saved(fixture.home)).toEqual(before);
    await ask(page, 'Start a safe replacement conversation');
    const after = saved(fixture.home);
    expect(after.filter(row => row.session_id === 'corrupt-newest')).toEqual(before.filter(row => row.session_id === 'corrupt-newest'));
    expect(after.at(-1).session_id).not.toBe('corrupt-newest');
  } finally { await fixture.close(); }
});

test('a restored prompt fallback changes after reverting the opening message', async ({page}) => {
  const fixture = await startFixture({disabled:true, respond:(_turn,res) => reply(res,'Normal answer')});
  try {
    seed(fixture.home, 'active', 'Original first prompt', 200);
    await page.goto(fixture.url);
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Original first prompt');
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await page.locator('.block.user .message-menu-trigger').first().click();
    await page.getByRole('menuitem', {name:'Revert chat', exact:true}).click();
    await expect(page.locator('#transcript .block.user')).toHaveCount(0);
    await expect(page.locator('.session-row.active .session-label')).not.toHaveText('Original first prompt');
    await ask(page, 'Replacement first prompt');
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Replacement first prompt');
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Replacement first prompt');
  } finally { await fixture.close(); }
});

test('History keeps keyboard focus modal and restores its trigger on dismissal', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    seed(fixture.home, 'archive', 'Archived prompt', 100);
    seed(fixture.home, 'active', 'Current prompt', 200);
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    const trigger = page.getByRole('button', {name:'Session history', exact:true});
    const dialog = page.getByRole('dialog', {name:'Session history', exact:true});
    for (const close of ['Escape','button']) {
      await trigger.click();
      await expect(dialog).toBeVisible();
      await dialog.locator('[data-session-reopen]').last().focus();
      await page.keyboard.press('Tab');
      // Native dialogs may focus the browser chrome at the wrap, but never the background UI.
      await page.keyboard.press('Tab');
      expect(await page.evaluate(() => Boolean(document.activeElement.closest('#session-history')))).toBe(true);
      if (close === 'Escape') await page.keyboard.press('Escape');
      else await dialog.getByRole('button', {name:'Close session history', exact:true}).click();
      await expect(dialog).toBeHidden();
      await expect(trigger).toBeFocused();
    }
  } finally { await fixture.close(); }
});

test('restored media prompts keep their text label across reload and History reopening', async ({page}) => {
  const fixture = await startFixture({disabled:true});
  try {
    seed(fixture.home, 'media-first', 'Describe this attachment', 200);
    const message = JSON.parse(saved(fixture.home)[0].content);
    message.content.push({type:'file',data:'aGk=',mime_type:'application/pdf'});
    const db = new DatabaseSync(join(fixture.home,'test.db'));
    try {
      db.exec('PRAGMA busy_timeout = 10000');
      db.prepare('UPDATE memory_messages SET content=? WHERE session_id=?').run(JSON.stringify(message),'media-first');
    }
    finally { db.close(); }
    await page.goto(fixture.url);
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Describe this attachment');
    await page.reload();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Describe this attachment');
    await closeSession(page);
    await page.getByRole('button', {name:'Session history', exact:true}).click();
    await page.locator('[data-session-reopen="media-first"]').click();
    await expect(page.locator('.session-row.active .session-label')).toHaveText('Describe this attachment');
  } finally { await fixture.close(); }
});

test('Escape from History leaves a running turn and a narrow-screen drawer alone', async ({page}) => {
  let release;
  const fixture = await startFixture({disabled:true, respond(_turn,res) {
    return new Promise(resolve => { release = () => { release=undefined; reply(res,'Normal answer'); resolve(); }; });
  }});
  try {
    seed(fixture.home, 'archive', 'Archived prompt', 100);
    seed(fixture.home, 'active', 'Current prompt', 200);
    await page.goto(fixture.url);
    const prompt = page.getByRole('textbox', {name:'Message', exact:true});
    await expect(prompt).toBeEnabled();
    await prompt.fill('Slow turn');
    await prompt.press('Enter');
    await expect.poll(() => Boolean(release)).toBe(true);
    for (const width of [1440,600]) {
      await page.setViewportSize({width,height:900});
      if (width === 600) await page.locator('#sessions-expand').click();
      await page.getByRole('button', {name:'Session history', exact:true}).click();
      const dialog = page.getByRole('dialog', {name:'Session history', exact:true});
      await expect(dialog).toBeVisible();
      await page.keyboard.press('Escape');
      await expect(dialog).toBeHidden();
      expect(await serverBusy(page,'active')).toBe(true);
      await expect(page.locator('#app')).not.toHaveClass(/\bsessions-collapsed\b/);
    }
    release();
    await expect(page.locator('#transcript')).toContainText('Normal answer');
  } finally { release?.(); await fixture.close(); }
});
