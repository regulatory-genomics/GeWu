import {expect,test} from '@playwright/test';
import {reply,startFixture} from './fixtures.mjs';

const chunk=(delta,reason=null)=>`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`;

test('model and effort queue while mode and Expert stay disabled during a turn',async({page})=>{
  let release;
  const gate=new Promise(resolve=>{release=resolve;});
  let turns=0;
  const fixture=await startFixture({disabled:true,extraModels:{fast:{provider:'openai-compatible'}},async respond(turn,res) {
    turns++;
    if (turns===1) {
      res.writeHead(200,{'content-type':'text/event-stream'});
      res.write(chunk({role:'assistant',content:'First answer started.'}));
      await gate;
      res.write(chunk({content:' First answer done.'}));
      res.end(chunk({},'stop')+'data: [DONE]\n\n');
      return;
    }
    reply(res,'Second answer.');
  }});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Start a long turn');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('First answer started.');
    const plan=page.locator('[data-mode="plan"]');
    const model=page.locator('#model-control');
    const menu=page.locator('#model-menu');
    const expert=page.locator('#status [data-expert-picker]');
    await expect(plan).toBeDisabled();
    await expect(expert).toBeDisabled();
    await expect(model).toBeEnabled();
    await model.click();
    await expect(menu.getByRole('menuitemradio',{checked:true})).toContainText('fixture');
    await page.keyboard.press('Escape');
    await expect(model).toBeFocused();
    await model.click();
    await menu.getByRole('menuitemradio',{name:/fast/}).click();
    await expect(model).toContainText('fast');
    await model.click();
    await expect(menu.getByRole('menuitemradio',{checked:true})).toContainText('fast');
    await menu.getByText('Thinking level').click();
    await menu.getByRole('menuitemradio',{name:'high',exact:true}).click();
    await expect(page.locator('.pending-switch')).toContainText('next turn');
    await expect(page.locator('#transcript')).not.toContainText('First answer done.');
    await expect(model).toHaveAttribute('title',/fast.*high/);
    release();
    await expect(page.locator('#transcript')).toContainText('First answer done.');
    await expect(page.locator('.pending-switch')).toHaveCount(0);
    await model.click();
    await menu.getByText('Thinking level').click();
    await expect(menu.getByRole('menuitemradio',{checked:true})).toHaveText('high');
    await menu.getByText('Back').click();
    await page.locator('#transcript').click();
    await expect(menu).toBeHidden();
    await expect(expert).toBeEnabled();
    await expect(plan).toBeEnabled();
    await plan.click();
    await expect(plan).toHaveAttribute('aria-pressed','true');
    await prompt.fill('Use the queued settings');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Second answer.');
    const used=fixture.requests.at(-1);
    expect(used.model).toBe('fast');
    expect(used.reasoning_effort).toBe('high');
    await page.screenshot({path:test.info().outputPath('pending-switch-1440.png')});
  } finally {
    release();
    await fixture.close();
  }
});

test('single model keeps thinking accessible and typing room at 320px',async({page})=>{
  const fixture=await startFixture({disabled:true});
  try {
    await page.setViewportSize({width:320,height:420});
    await page.goto(fixture.url);
    const model=page.locator('#composer #model-control');
    await expect(model).toContainText('fixture');
    await expect(page.locator('#model-control + #send')).toBeVisible();
    expect((await page.locator('#prompt').boundingBox()).width).toBeGreaterThan(200);
    await model.press('Enter');
    const menu=page.locator('#model-menu');
    await expect(menu.locator('.model-group-label')).toHaveCount(0);
    await expect(menu.getByRole('menuitemradio',{checked:true})).toBeDisabled();
    await page.keyboard.press('ArrowRight');
    await expect(menu.getByText('Back')).toBeVisible();
    const box=await menu.boundingBox();
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x+box.width).toBeLessThanOrEqual(320);
    expect(box.y).toBeGreaterThanOrEqual(0);
    expect(box.y+box.height).toBeLessThan((await model.boundingBox()).y);
    await page.keyboard.press('ArrowLeft');
    await expect(menu.getByText('Thinking level')).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(model).toBeFocused();
  } finally {
    await fixture.close();
  }
});
