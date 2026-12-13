import {expect,test} from '@playwright/test';
import {openPreview,startFixture} from './fixtures.mjs';
import {appendFile} from 'node:fs/promises';
import {join} from 'node:path';

test('canvas focus preserves the live frame, draft and normal dock widths', async ({page})=>{
  const fixture=await startFixture();
  try {
    await appendFile(join(fixture.packagePath,'web/view.mjs'),`
      const expand=document.createElement('button');expand.textContent='Plugin expand';
      expand.onclick=async()=>{try{window.maximizeResult=await rpc('maximize',{});}catch(error){window.maximizeResult={error:error.message};}};
      document.body.append(expand);
    `);
    await page.setViewportSize({width:1440,height:900});
    await fixture.openWorkspace(page);
    await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    const frame=page.frameLocator('iframe[title="Demo View"]');
    await expect(frame.getByRole('heading')).toHaveText('GeWu connected');
    await frame.locator('body').evaluate(()=>{window.liveCanvas='same document';});
    const composer=page.getByRole('textbox',{name:'Message'});
    await composer.fill('unfinished request');
    const normalWidth=await page.locator('#app').evaluate(app=>parseFloat(app.style.getPropertyValue('--panel-width')));
    await expect.poll(async()=>Math.round((await page.locator('#sidebar').boundingBox()).width)).toBe(normalWidth);
    const before=await page.locator('#sidebar').boundingBox();
    await page.getByRole('button',{name:'Expand editor',exact:true}).click({timeout:5000});
    const dock=await page.locator('#sidebar').boundingBox();
    const chat=await page.locator('#transcript').boundingBox();
    expect(dock.x).toBeLessThan(2);
    expect(dock.width).toBeGreaterThan(900);
    expect(chat.x).toBeGreaterThanOrEqual(dock.x+dock.width-2);
    const divider=page.getByRole('separator',{name:'Resize conversation'});
    await divider.press('ArrowLeft');
    expect((await page.locator('#transcript').boundingBox()).width).toBeGreaterThan(chat.width+20);
    const box=await divider.boundingBox();
    await page.mouse.move(box.x+box.width/2,box.y+box.height/2);
    await page.mouse.down();await page.mouse.move(box.x-80,box.y+box.height/2,{steps:8});await page.mouse.up();
    expect((await page.locator('#transcript').boundingBox()).width).toBeGreaterThan(chat.width+70);
    await page.getByRole('button',{name:'Restore layout',exact:true}).click();
    await expect.poll(async()=>Math.round((await page.locator('#sidebar').boundingBox()).width)).toBe(Math.round(before.width));
    expect(await frame.locator('body').evaluate(()=>window.liveCanvas)).toBe('same document');
    await expect(composer).toHaveValue('unfinished request');
    await frame.getByRole('button',{name:'Read native service'}).click();
    await expect(frame.getByRole('heading')).toContainText('Native service');
    await frame.getByRole('button',{name:'Plugin expand',exact:true}).click();
    await expect(page.locator('#app')).toHaveClass(/canvas-focus/);
    expect(await frame.locator('body').evaluate(()=>window.maximizeResult)).toEqual({maximized:true});
    await page.getByRole('tab',{name:'FILES',exact:true}).click();
    await expect(page.locator('#app')).not.toHaveClass(/canvas-focus/);
    await frame.locator('body').evaluate(()=>Array.from(document.querySelectorAll('button')).find(b=>b.textContent==='Plugin expand').click());
    await expect.poll(()=>frame.locator('body').evaluate(()=>window.maximizeResult?.error)).toContain('active application');
  } finally {await fixture.close();}
});

test('canvas conversation docks responsively, retains drafts and resets focus on reload', async ({page})=>{
  const fixture=await startFixture();
  try {
    await page.setViewportSize({width:1440,height:900});
    await fixture.openWorkspace(page);await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    await expect(page.frameLocator('iframe[title="Demo View"]').getByRole('heading')).toHaveText('GeWu connected');
    const composer=page.getByRole('textbox',{name:'Message'});
    await composer.fill('keep this draft');
    await page.getByRole('button',{name:'Expand editor',exact:true}).click({timeout:5000});
    await page.getByLabel('Conversation position').selectOption('bottom');
    await expect(page.locator('#transcript')).toBeHidden();await expect(composer).toBeVisible();
    await page.getByRole('button',{name:'Show conversation',exact:true}).click();
    const dock=await page.locator('#sidebar').boundingBox(),chat=await page.locator('#transcript').boundingBox();
    expect(chat.y).toBeGreaterThanOrEqual(dock.y+dock.height-2);
    await page.getByLabel('Conversation position').selectOption('hidden');await expect(composer).toBeHidden();
    await page.getByLabel('Conversation position').selectOption('right');await expect(composer).toHaveValue('keep this draft');
    for(const width of [1440,768,400]) {
      await page.setViewportSize({width,height:900});
      await expect(page.locator('#app')).toHaveClass(/canvas-focus/);
      await expect.poll(()=>page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    }
    await expect(page.locator('#app')).toHaveAttribute('data-chat-dock','bottom');
    await page.setViewportSize({width:1440,height:900});await expect(page.locator('#app')).toHaveAttribute('data-chat-dock','right');
    await expect(composer).toHaveValue('keep this draft');
    await page.reload();await openPreview(page);
    await expect(page.locator('#app')).not.toHaveClass(/canvas-focus/);
    await page.getByRole('button',{name:'Expand editor',exact:true}).click();
    await page.getByRole('button',{name:'Close',exact:true}).click();
    await expect(page.locator('#app')).not.toHaveClass(/canvas-focus/);
  } finally {await fixture.close();}
});

test('compact canvas exposes pending questions and Stop when chat is hidden', async ({page})=>{
  const fixture=await startFixture();
  try {
    await fixture.openWorkspace(page);await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    await expect(page.frameLocator('iframe[title="Demo View"]').getByRole('heading')).toHaveText('GeWu connected');
    await page.getByRole('button',{name:'Expand editor',exact:true}).click({timeout:5000});
    await page.getByLabel('Conversation position').selectOption('bottom');
    const prompt=page.getByRole('textbox',{name:'Message'});
    const ask='call question {"questions":[{"header":"Slide","question":"Keep this image?","options":[{"label":"Keep","description":"Retain it"}],"custom":false}]}';
    await prompt.fill(ask);await prompt.press('Enter');
    await page.getByRole('button',{name:'Answer question',exact:true}).click();
    await page.getByRole('radio',{name:'Keep Retain it'}).check();await page.getByRole('button',{name:'Submit',exact:true}).click();
    await expect(page.locator('.question-form')).toHaveCount(0);await expect(page.locator('#canvas-notice')).toHaveText('Idle');
    await prompt.fill(ask);await prompt.press('Enter');await expect(page.locator('.question-form')).toHaveCount(1);
    await page.getByLabel('Conversation position').selectOption('hidden');await page.getByRole('button',{name:'Answer question',exact:true}).click();
    await expect(page.locator('.question-form')).toBeVisible();
    await page.getByLabel('Conversation position').selectOption('hidden');await page.getByRole('button',{name:'Stop conversation',exact:true}).click();
    await expect(page.locator('#canvas-notice')).toHaveText('Idle');
  } finally {await fixture.close();}
});

const openCalls = (page) => {
  const calls = [];
  page.on('websocket', ws => ws.on('framesent', ({payload}) => {
    try {
      const message = JSON.parse(String(payload));
      if (message.op === 'plugin' && message.plugin?.action === 'open') calls.push(message.plugin);
    } catch {}
  }));
  return calls;
};

test('Preview shares the Files/Tools dock and resizing moves the transcript edge', async ({page})=>{
  const fixture=await startFixture();
  try {
    await page.setViewportSize({width:1440,height:900});
    await fixture.openWorkspace(page);
    await expect(page.getByRole('textbox',{name:'Message'})).toBeEnabled();
    await page.getByRole('button',{name:'Show files'}).click();
    const tabs=page.locator('[data-sidebar-tab]');
    await expect(tabs).toHaveText(['FILES','TOOLS','PREVIEW']);
    await expect.poll(async()=>Math.round((await page.locator('#sidebar').boundingBox()).width)).toBe(240);

    const transcript=page.locator('#transcript');
    const narrow=await transcript.boundingBox();
    await page.getByRole('tab',{name:'PREVIEW'}).click();
    const wide=await transcript.boundingBox();
    const dock=await page.locator('#sidebar').boundingBox();
    // Switching the manager tab keeps the Files width; opening an application
    // is the action that asks the dock for more room.
    expect(wide.width).toBeCloseTo(narrow.width,0);
    // The dock shares the row: it must not sit on top of the transcript.
    expect(wide.x + wide.width).toBeLessThanOrEqual(dock.x + 2);

    const resizer=page.getByRole('separator',{name:'Resize panels'});
    const before=(await page.locator('#sidebar').boundingBox()).width;
    const box=await resizer.boundingBox();
    await page.mouse.move(box.x+box.width/2, box.y+box.height/2);
    await page.mouse.down();
    await page.mouse.move(box.x-160, box.y+box.height/2, {steps:8});
    await page.mouse.up();
    const after=(await page.locator('#sidebar').boundingBox()).width;
    expect(after).toBeGreaterThan(before+120);
    await page.reload();
    await openPreview(page);
    await expect.poll(async()=>(await page.locator('#sidebar').boundingBox()).width).toBeGreaterThan(before+120);
  } finally {await fixture.close();}
});

test('stopping a plugin then reloading never starts it again', async ({page})=>{
  const fixture=await startFixture();
  try {
    const opens=openCalls(page);
    await fixture.openWorkspace(page);
    await expect(page.getByRole('textbox',{name:'Message'})).toBeEnabled();
    await openPreview(page);
    await page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true}).click();
    await expect(page.frameLocator('iframe[title="Demo View"]').getByRole('heading')).toHaveText('GeWu connected');
    expect(opens.length).toBe(1);

    await page.getByRole('button',{name:'Plugins',exact:true}).click();
    await page.getByRole('button',{name:'Stop',exact:true}).click();
    await expect(page.locator('iframe[title="Demo View"]')).toHaveCount(0);
    await expect(page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true})).toBeVisible();

    const before=opens.length;
    await page.reload();
    await openPreview(page);
    await expect(page.locator('.plugin-row').filter({hasText:'Demo adapter'}).getByRole('button',{name:'Open…',exact:true})).toBeVisible();
    await expect(page.locator('iframe[title="Demo View"]')).toHaveCount(0);
    expect(opens.length).toBe(before);
  } finally {await fixture.close();}
});
