import {expect,test} from '@playwright/test';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

test('large uploads and stored attachments stream over HTTP',async({page})=>{
  const fixture=await startFixture({disabled:true});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');

    // Larger than the 1 MiB upstream WebSocket frame that used to fail with
    // "connection actor stopped".
    const clip=Buffer.alloc(2*1024*1024+11,0x2e);
    await page.locator('#file-upload').setInputFiles({
      name:'少年.bin', mimeType:'application/octet-stream', buffer:clip,
    });
    await expect.poll(async()=>{
      try { return (await readFile(join(fixture.root,'少年.bin'))).equals(clip); }
      catch { return false; }
    }).toBe(true);
    await page.getByRole('button',{name:'Show files',exact:true}).click();
    await expect(page.locator('.tree-file[data-path="少年.bin"]')).toBeVisible();
    await expect(page.locator('#transcript')).not.toContainText('reconnected to server');

    // A large non-media attachment streams into the session's store and the
    // ask that references it resolves by name.
    const data=Buffer.alloc(2*1024*1024+5,0x61);
    await page.locator('#attachment-upload').setInputFiles({
      name:'data.bin', mimeType:'application/octet-stream', buffer:data,
    });
    await expect(page.locator('#attachments')).toContainText('data.bin (stored)');
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await prompt.fill('Inspect this attachment');
    await prompt.press('Enter');
    await expect.poll(()=>fixture.requests.some(turn=>
      JSON.stringify(turn.messages).includes('(2.0 MB) stored at'),
    )).toBe(true);
    const sent=fixture.requests.find(turn=>
      JSON.stringify(turn.messages).includes('(2.0 MB) stored at'),
    );
    expect(JSON.stringify(sent.messages)).toContain(join(fixture.home,'attachments'));
  } finally {await fixture.close();}
});
