import {expect,test} from '@playwright/test';
import {cp,mkdir,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture,openPreview} from './fixtures.mjs';

test('a missing installed runtime is shown as blocked without offering Open', async ({page}) => {
  const fixture = await startFixture({marketplace:async ({temp,pkg}) => {
    const root = join(temp,'.gewu');
    const packagePath = 'plugins/demo/generations/demo-0.1.0/package';
    await mkdir(join(root,packagePath), {recursive:true});
    await cp(pkg,join(root,packagePath), {recursive:true});
    await writeFile(join(root,'plugins/state.json'),JSON.stringify({version:1,plugins:{demo:{
      channel:'stable',enabled:true,activeGeneration:'demo-0.1.0',generations:{'demo-0.1.0':{
        releaseId:'demo-0.1.0',packagePath,runtimePath:'plugins/demo/generations/demo-0.1.0/runtime',
        packageSha256:'local-directory',runtimeSha256:null,installedAt:'local',
      }},
    }}}));
    return {};
  }});
  try {
    await fixture.openWorkspace(page);
    await page.getByRole('textbox',{name:'Message'}).fill('Initialize blocked inventory');
    await page.getByRole('button',{name:/^Send/}).click();
    await expect(page.getByText('No plugin tool selected.',{exact:true})).toBeVisible();
    await openPreview(page);
    const row = page.locator('.plugin-row').filter({has:page.locator('.plugin-head strong',{hasText:'demo'})});
    await expect(row).toHaveCount(1);
    await expect(row).toContainText('runtime');
    await expect(row.getByRole('button',{name:/^Open/})).toHaveCount(0);
  } finally { await fixture.close(); }
});

for (const disabled of [false,true]) {
  test(`ordinary previews, attachments and sessions with plugin disabled=${disabled}`, async ({page})=>{
    const fixture=await startFixture({disabled});
    try {
      await writeFile(join(fixture.root,'preview.html'),'<h1>Workspace HTML preview</h1>');
      await fixture.openWorkspace(page);
      const prompt=page.getByRole('textbox',{name:'Message'});
      await expect(prompt).toBeEnabled();
      // Upstream defers the cwd tree until this tab owns a session.
      await prompt.fill('Initialize the conversation');
      await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
      await prompt.press('Enter');
      await expect(page.getByText('No plugin tool selected.',{exact:true})).toBeVisible();
      const reveal=page.getByRole('button',{name:'Show files'});
      if (await reveal.isVisible()) await reveal.click();
      await page.getByRole('button',{name:'Refresh files'}).click();
      await page.locator('[data-path="example.txt"]').click();
      const overlay=page.getByRole('dialog',{name:'File preview',exact:true});
      await expect(overlay).toBeVisible();
      await expect(overlay.locator('pre')).toContainText('original text');
      await page.keyboard.press('Escape');
      await expect(overlay).toBeHidden();

      await page.locator('[data-path="preview.html"]').click({button:'right'});
      const [preview]=await Promise.all([
        page.waitForEvent('popup'),
        page.getByRole('menuitem',{name:'Preview',exact:true}).click(),
      ]);
      await expect(preview.getByRole('heading')).toHaveText('Workspace HTML preview');
      const response=await preview.request.get(preview.url());
      expect(response.headers()['content-security-policy']).toContain('sandbox');
      await preview.close();

      await page.locator('#attachment-upload').setInputFiles({
        name:'shot.png', mimeType:'image/png',
        buffer:Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==','base64'),
      });
      await expect(page.locator('#attachments')).toContainText('shot.png');
      await prompt.fill('Inspect this attachment');
      await prompt.press('Enter');
      await expect(page.locator('#attachments')).toBeHidden();
      await expect.poll(()=>fixture.requests.some(turn=>turn.messages.some(message=>
        message.role==='user' && Array.isArray(message.content) && message.content.some(part=>part.type==='image_url'),
      ))).toBe(true);
      await expect(prompt).toBeEnabled();
      const first=await page.locator('[data-session-tab]').first().getAttribute('data-session-tab');
      await page.locator('[data-session-new-workspace="cwd"]').click();
      await expect(page.locator('[data-session-tab]')).toHaveCount(2);
      await page.locator(`[data-session-tab="${first}"]`).click();
      await expect(page.locator('#transcript')).toContainText('Inspect this attachment');
    } finally {await fixture.close();}
  });
}

test('ordinary workspace plugins can configure session tool profiles', async ({page}) => {
  const fixture = await startFixture();
  try {
    await fixture.openWorkspace(page);
    await page.getByRole('textbox', {name:'Message'}).fill('Initialize profile settings');
    await page.getByRole('button', {name:/^Send/}).click();
    await expect(page.getByText('No plugin tool selected.', {exact:true})).toBeVisible();
    await openPreview(page);
    const row = page.locator('.plugin-row').filter({has:page.locator('.plugin-head strong', {hasText:'Demo adapter'})});
    await row.getByText('Advanced', {exact:true}).click();
    const workflow = row.getByRole('checkbox', {name:'workflow-authoring', exact:true});
    await expect(workflow).toBeVisible();
    await workflow.check();
    await expect(row.locator('.plugin-advanced')).not.toHaveAttribute('open', '');
    await page.reload();
    await openPreview(page);
    await row.getByText('Advanced', {exact:true}).click();
    await expect(workflow).toBeChecked();
  } finally { await fixture.close(); }
});
