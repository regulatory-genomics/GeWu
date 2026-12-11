import {expect,test} from '@playwright/test';
import {reply,startFixture} from './fixtures.mjs';

const chunk=(delta,reason=null)=>`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`;

test('model, effort, and mode switches queue during a turn and apply to the next one',async({page})=>{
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
    const model=page.locator('[data-model-picker]');
    const effort=page.locator('[data-effort-picker]');
    // Switches stay usable while the turn runs.
    await expect(plan).toBeEnabled();
    await expect(model).toBeEnabled();
    await expect(effort).toBeEnabled();
    await plan.click();
    await expect(plan).toHaveAttribute('aria-pressed','true');
    await model.selectOption('local/fast');
    await effort.selectOption('high');
    // Leaving the picker applies the status deferred while it was focused.
    await page.locator('#transcript').click();
    await expect(page.locator('.pending-switch')).toContainText('next turn');
    await expect(page.locator('#transcript')).not.toContainText('First answer done.');
    await expect(model).toHaveValue('local/fast');
    await expect(effort).toHaveValue('high');
    release();
    await expect(page.locator('#transcript')).toContainText('First answer done.');
    await expect(page.locator('.pending-switch')).toHaveCount(0);
    await expect(model).toHaveValue('local/fast');
    await expect(effort).toHaveValue('high');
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
