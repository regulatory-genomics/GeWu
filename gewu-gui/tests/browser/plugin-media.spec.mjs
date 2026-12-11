import {test,expect} from '@playwright/test';
import {startFixture} from './fixtures.mjs';
import {readFile} from 'node:fs/promises';

// The clip is committed so the suite needs no ffmpeg or package install.
const video = new URL('./media/video.mp4',import.meta.url);

test('media Preview renews an expired resource and mints a fresh ticket when downloading',async({page})=>{
  const bytes=await readFile(video),fixture=await startFixture();
  try {
    await page.route('**/expired.mp4',r=>r.fulfill({status:404,body:'expired'}));
    await page.route('**/fresh.mp4*',r=>r.fulfill({status:200,contentType:'video/mp4',body:bytes}));
    await fixture.openWorkspace(page);
    await page.evaluate(async()=>{
      const {preview}=await import('/editor.mjs');const container=document.createElement('section');container.id='renewable-preview';document.body.append(container);
      window.resourceResolves=0;
      preview(container,'/expired.mp4',{uri:'workspace:///video.mp4',type:'demo.video',mimeType:'video/mp4'},async()=>`/fresh.mp4?ticket=${++window.resourceResolves}`);
    });
    await expect.poll(()=>page.locator('#renewable-preview video').evaluate(v=>v.readyState)).toBeGreaterThan(0);
    expect(await page.evaluate(()=>window.resourceResolves)).toBe(1);
    expect(new URL(await page.locator('#renewable-preview').getByRole('link',{name:'Download'}).getAttribute('href'),page.url()).searchParams.get('download')).toBe('1');
    const download=page.waitForEvent('download');await page.locator('#renewable-preview').getByRole('link',{name:'Download'}).click();
    expect((await download).suggestedFilename()).toBe('video.mp4');
    expect(await page.evaluate(()=>window.resourceResolves)).toBe(2);
  }finally{await fixture.close();}
});
