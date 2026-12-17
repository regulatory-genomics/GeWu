import {expect,test} from '@playwright/test';
import {appendFile,readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {openPreview,startFixture} from './fixtures.mjs';

test('switching sessions keeps a closed application panel closed', async ({page})=>{
  const fixture=await startFixture();
  const showSessions=async()=>{
    const button=page.getByRole('button',{name:'Open sidebar',exact:true});
    if(await button.isVisible())await button.click();
  };
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox',{name:'Message'})).toBeEnabled();
    await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    await expect(page.frameLocator('iframe[title="Demo View"]').getByRole('heading')).toHaveText('GeWu connected');
    await page.getByRole('button',{name:'Hide files',exact:true}).click();
    await expect(page.locator('#sidebar')).toBeHidden();
    await showSessions();
    const original=await page.locator('[data-session-tab][aria-selected="true"], [data-session-tab]').first().getAttribute('data-session-tab');
    await page.locator('[data-session-new]').click();
    await page.locator('[data-new-session-create]').first().click();
    await expect(page.locator('[data-session-tab]')).toHaveCount(2);
    await page.locator(`[data-session-tab="${original}"]`).click();
    await expect(page.locator('iframe[title="Demo View"]')).toHaveCount(1);
    await expect(page.locator('#sidebar')).toBeHidden();
    await page.getByRole('button',{name:'Show files',exact:true}).click();
    await page.getByRole('tab',{name:'PREVIEW'}).click();
    await expect(page.frameLocator('iframe[title="Demo View"]').getByRole('heading')).toHaveText('GeWu connected');
  } finally {await fixture.close();}
});

test('view calls wait without blocking other requests, resolve in bulk and reject unknown methods', async ({page})=>{
  const fixture=await startFixture();
  try {
    await appendFile(join(fixture.packagePath,'web/view.mjs'),'\nglobalThis.fixtureRpc=(...args)=>rpc(...args);');
    await writeFile(join(fixture.root,'bulk.txt'),'bulk resource');
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox',{name:'Message'})).toBeEnabled();
    await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    const frame=page.frameLocator('iframe[title="Demo View"]');
    await expect(frame.getByRole('heading')).toHaveText('GeWu connected');
    const result=await frame.locator('body').evaluate(async()=>{
      const rpc=globalThis.fixtureRpc;
      const slow=await rpc('callTool',{tool:'wait',args:{}});
      const pending=rpc('waitCall',{callId:slow.callId,timeoutMs:2500});
      const start=performance.now();
      const echo=await rpc('callTool',{tool:'echo',args:{value:9}});
      const latency=performance.now()-start;
      const done=await rpc('waitCall',{callId:echo.callId,timeoutMs:1000});
      const legacy=await rpc('getCall',{callId:echo.callId});
      const timed=await pending;
      const resources=await rpc('resolveResources',{resources:[{uri:'workspace:///bulk.txt',type:'text'},{uri:'workspace:///missing.txt',type:'text'}]});
      const unknown=await Promise.race([
        rpc('unknownMethod',{}).then(()=> 'unexpected success',error=>error.message),
        new Promise(resolve=>setTimeout(()=>resolve('unanswered'),1200)),
      ]);
      return {latency,done,legacy,timed,resources,unknown};
    });
    expect(result.latency).toBeLessThan(1500);
    expect(result.done.result.data.value).toBe(9);
    expect(result.legacy.result.data.value).toBe(9);
    expect(result.timed.status).toBe('running');
    expect(result.resources[0].url).toMatch(/^\/plugin-data\//);
    expect(result.resources[1].error).toBeTruthy();
    expect(result.unknown).toBe('Unknown view method unknownMethod');
  } finally {await fixture.close();}
});

test('binds an opaque frame, streams native HTTP, restores state and revokes stale assets', async ({page})=>{
  const fixture=await startFixture();
  try {
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox',{name:'Message'})).toBeEnabled();
    await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    const frame=page.frameLocator('iframe[title="Demo View"]');
    await expect(frame.getByRole('heading')).toHaveText('GeWu connected');
    await expect(page.locator('iframe[title="Demo View"]')).toHaveAttribute('sandbox','allow-scripts allow-downloads');
    const download = page.waitForEvent('download');
    await frame.locator('body').evaluate(body => {
      const link=document.createElement('a');link.href='./view.mjs?download=1';link.download='view.mjs';link.textContent='Download fixture';body.append(link);
    });
    await frame.getByRole('link',{name:'Download fixture'}).click();
    const downloaded=await download;
    expect(downloaded.suggestedFilename()).toBeTruthy();
    expect(await readFile(await downloaded.path(),'utf8')).toBe(await readFile(join(fixture.packagePath,'web/view.mjs'),'utf8'));
    await frame.getByRole('button',{name:'Read native service'}).click();
    await expect(frame.getByRole('heading')).toHaveText('Native service: 7');
    await frame.getByRole('button',{name:'Read native stream'}).click();
    await expect(frame.getByRole('heading')).toHaveText('First event arrived');
    fixture.finishNativeStream();
    await expect(frame.getByRole('heading')).toHaveText('Last event arrived');
    await frame.getByRole('button',{name:'Save view state'}).click();
    await expect(frame.getByRole('heading')).toHaveText('View state saved');
    // Plugin activation may bind a session before any chat turn exists.
    await page.reload();
    await openPreview(page);
    await expect(frame.getByRole('heading')).toHaveText('Saved state restored');
    // Chat emits tabs/snapshots. Neither may recreate the live iframe document.
    await frame.locator('body').evaluate(body => { body.dataset.live = 'original'; });
    const prompt = page.getByRole('textbox', {name:'Message'});
    await prompt.fill('Read the adapter evidence');
    await prompt.press('Enter');
    await expect(page.getByText('The adapter returned a result.', {exact:true})).toBeVisible();
    await expect(frame.locator('body')).toHaveAttribute('data-live', 'original');
    await frame.getByRole('button',{name:'Read native service'}).click();
    await expect(frame.getByRole('heading')).toHaveText('Native service: 7');
    await page.getByRole('button', {name:'Plugins',exact:true}).click();
    await page.locator('.plugin-advanced > summary').first().click();
     await page.getByText('Tools (6)', {exact:true}).click();
    await expect(page.locator('.plugin-tools').first()).toContainText('echo');
     await page.locator('.plugin-tools summary').filter({hasText:'wait · workspace · read'}).click();
    await expect(page.getByText('Wait in the fixture', {exact:true})).toBeVisible();
    await page.getByRole('button', {name:'Demo View',exact:true}).click();
    const originalAsset = await page.locator('iframe[title="Demo View"]').getAttribute('src');
    await appendFile(join(fixture.packagePath, 'web/index.html'), '<p>Updated web asset</p>');
    await page.getByRole('button', {name:'Reload view',exact:true}).click({timeout:5000});
    await expect(frame.getByRole('heading')).toHaveText('Saved state restored');
    await expect(frame.getByText('Updated web asset')).toBeVisible();
    await expect.poll(async()=> (await page.request.get(originalAsset)).status()).toBe(404);
    await page.reload();
    await openPreview(page);
    await expect(frame.getByRole('heading')).toHaveText('Saved state restored');
    const asset=await page.locator('iframe[title="Demo View"]').getAttribute('src');
    await page.getByRole('button',{name:'Close',exact:true}).click();
    await expect.poll(async()=> (await page.request.get(asset)).status()).toBe(404);
  } finally { await fixture.close(); }
});

test('one plugin inventory request serves a session switch and its panel sync', async ({page})=>{
  const fixture=await startFixture();
  try {
    await page.addInitScript(()=>{
      const send=WebSocket.prototype.send;
      window.__pluginLists=0;
      WebSocket.prototype.send=function(data){
        try {
          const frame=JSON.parse(data);
          if(frame.op==='plugin'&&frame.plugin?.action==='list') window.__pluginLists++;
        } catch {}
        return send.call(this,data);
      };
    });
    await page.goto(fixture.url);
    await expect(page.getByRole('textbox',{name:'Message'})).toBeEnabled();
    await openPreview(page);
    const first=await page.locator('.session-row.active [data-session-tab]').getAttribute('data-session-tab');
    await page.locator('[data-session-new-workspace="other"]').click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await page.waitForTimeout(300);
    await page.evaluate(()=>{ window.__pluginLists=0; });
    await page.locator(`[data-session-tab="${first}"]`).click();
    await expect(page.locator('[data-session-workspace-group="cwd"] .session-row.active')).toHaveCount(1);
    await page.waitForTimeout(400);
    expect(await page.evaluate(()=>window.__pluginLists)).toBe(1);
  } finally { await fixture.close(); }
});
