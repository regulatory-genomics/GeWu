import {expect, test} from '@playwright/test';
import {DatabaseSync} from 'node:sqlite';
import {join} from 'node:path';
import {mkdir, rm} from 'node:fs/promises';
import {startFixture} from './fixtures.mjs';

function remembered(home) {
  const db = new DatabaseSync(join(home, 'test.db'), {readOnly:true});
  try { return db.prepare('SELECT workspace_id,path FROM workspace_roots ORDER BY added_ms,workspace_id').all(); }
  finally { db.close(); }
}

test('a folder opened from the picker is offered after a restart until it disappears', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off'});
  try {
    const picked = join(fixture.root, 'picked');
    await mkdir(picked);
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();

    await page.getByRole('button', {name:'Open workspace', exact:true}).click();
    const picker = page.locator('#session-workspace-picker');
    await picker.getByRole('button', {name:'Browse server directories →'}).click();
    await picker.getByRole('button', {name:'picked', exact:true}).click();
    await picker.getByRole('button', {name:'Open this directory'}).click();
    await expect(picker).toHaveCount(0);
    const group = page.locator('[data-session-workspace-group][data-workspace-path$="/picked"]');
    await expect(group).toHaveCount(1);
    await expect(group.locator('.session-row.active')).toHaveCount(1);
    await expect.poll(() => remembered(fixture.home).map(row => row.path)).toContainEqual(expect.stringMatching(/\/picked$/));

    await fixture.restart();
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('[data-session-workspace-group][data-workspace-path$="/picked"]')).toHaveCount(1);
    await page.getByRole('button', {name:'Open workspace', exact:true}).click();
    await expect(page.locator('#session-workspace-picker .session-workspace-option').filter({hasText:'/picked'})).toHaveCount(1);
    await page.locator('#session-workspace-picker [data-new-session-close]').click();

    await rm(picked, {recursive:true, force:true});
    await fixture.restart();
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('[data-session-workspace-group][data-workspace-path$="/picked"]')).toHaveCount(0);
    await page.getByRole('button', {name:'Open workspace', exact:true}).click();
    await expect(page.locator('#session-workspace-picker .session-workspace-option').filter({hasText:'/picked'})).toHaveCount(0);
    await expect.poll(() => remembered(fixture.home)).toEqual([]);
  } finally { await fixture.close(); }
});

test('a closed folder is dropped from the server list and stays closed after a restart', async ({page}) => {
  const fixture = await startFixture({disabled:true, titleModel:'off'});
  try {
    const picked = join(fixture.root, 'closed');
    await mkdir(picked);
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();

    await page.getByRole('button', {name:'Open workspace', exact:true}).click();
    const picker = page.locator('#session-workspace-picker');
    await picker.getByRole('button', {name:'Browse server directories →'}).click();
    await picker.getByRole('button', {name:'closed', exact:true}).click();
    await picker.getByRole('button', {name:'Open this directory'}).click();
    await expect(picker).toHaveCount(0);
    const group = page.locator('[data-session-workspace-group][data-workspace-path$="/closed"]');
    await expect(group).toHaveCount(1);
    await expect.poll(() => remembered(fixture.home).map(row => row.path)).toContainEqual(expect.stringMatching(/\/closed$/));

    await group.locator('[data-session-workspace-menu]').click();
    await page.getByRole('menuitem', {name:'Close', exact:true}).click();
    await expect(group).toHaveCount(0);
    await expect.poll(() => remembered(fixture.home)).toEqual([]);

    await fixture.restart();
    await page.reload();
    await expect(page.getByRole('textbox', {name:'Message', exact:true})).toBeEnabled();
    await expect(page.locator('[data-session-workspace-group][data-workspace-path$="/closed"]')).toHaveCount(0);
    await page.getByRole('button', {name:'Open workspace', exact:true}).click();
    await expect(page.locator('#session-workspace-picker .session-workspace-option').filter({hasText:'/closed'})).toHaveCount(0);
  } finally { await fixture.close(); }
});
