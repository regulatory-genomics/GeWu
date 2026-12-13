import {expect,test} from '@playwright/test';
import {mkdir,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

const pixel=Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==','base64');

test('the files sidebar renders image previews instead of rejecting or sourcing them',async({page})=>{
  const fixture=await startFixture({disabled:true});
  try {
    await mkdir(join(fixture.root,'shots'));
    await writeFile(join(fixture.root,'shots','diagram.svg'),'<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="teal"/></svg>');
    await writeFile(join(fixture.root,'shots','pixel.png'),pixel);
    await writeFile(join(fixture.root,'site.html'),'<h1>hi</h1>');
    await page.setViewportSize({width:1440,height:900});
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await prompt.fill('Open a session before browsing files');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('No plugin tool selected.');
    await page.getByRole('button',{name:'Show files',exact:true}).click();
    await page.getByRole('button',{name:'Refresh files',exact:true}).click();
    const dir=page.locator('.tree-dir[data-path="shots"]');
    await expect(dir).toBeVisible();
    await dir.click();
    const overlay=page.locator('#file-preview');
    const image=overlay.locator('.preview-image img');
    const expectRendered=async()=>{
      await expect(image).toBeVisible();
      await expect.poll(()=>image.evaluate(node=>node.complete&&node.naturalWidth>0)).toBe(true);
      expect(await image.getAttribute('src')).toMatch(/^\/preview\/[0-9a-f-]{36}$/);
    };

    await page.locator('.tree-file[data-path="shots/pixel.png"]').click();
    await expect(overlay).toBeVisible();
    await expect(overlay.locator('.preview-title')).toHaveText('shots/pixel.png');
    await expect(overlay.locator('.preview-content')).toHaveCount(0);
    await expectRendered();
    await overlay.locator('[data-preview-close]').click();
    await expect(overlay).toBeHidden();

    await page.locator('.tree-file[data-path="shots/diagram.svg"]').click();
    await expectRendered();
    await overlay.locator('[data-preview-close]').click();
    await expect(overlay).toBeHidden();

    // HTML keeps the text preview in the sidebar.
    await page.locator('.tree-file[data-path="site.html"]').click();
    await expect(overlay.locator('.preview-content')).toContainText('<h1>hi</h1>');
    await expect(overlay.locator('.preview-image')).toHaveCount(0);
    await overlay.locator('[data-preview-close]').click();

    // The context menu's Preview now admits images, and the ticket renders
    // them as themselves in the popup window.
    await page.locator('.tree-file[data-path="shots/diagram.svg"]').click({button:'right'});
    const previewItem=page.locator('#file-menu [data-file-preview]');
    await expect(previewItem).toBeVisible();
    const popupEvent=page.context().waitForEvent('page');
    await previewItem.click();
    const popup=await popupEvent;
    await popup.waitForURL(/\/preview\/[0-9a-f-]{36}$/);
    await expect(popup.locator('svg')).toBeVisible();
    await popup.close();
    await expect(page.locator('#transcript')).toContainText('connected');
    await page.screenshot({path:test.info().outputPath('file-preview-images-1440.png')});
  } finally { await fixture.close(); }
});
