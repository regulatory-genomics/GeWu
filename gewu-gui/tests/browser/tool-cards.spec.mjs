import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';

const sse=(res)=>{
  res.writeHead(200,{'content-type':'text/event-stream'});
  const send=(delta,finish=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:finish}]})}\n\n`);
  return send;
};

test('an expanded running tool shows its full command', async ({page})=>{
  const command='printf %s "a padded command that is far wider than the one-line title row allows"; sleep 4; echo finished';
  const fixture=await startFixture({respond:async(turn,res)=>{
    const send=sse(res);
    const ran=turn.messages.some(message=>message.role==='tool');
    if (!ran) {
      send({role:'assistant',tool_calls:[{index:0,id:'bash-1',type:'function',function:{name:'bash',arguments:JSON.stringify({command})}}]});
      send({},'tool_calls');
    } else {
      send({role:'assistant',content:'The command finished.'});
      send({},'stop');
    }
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('run the slow command');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');

    const row=page.locator('.tool-row').first();
    await expect(row).toBeVisible();
    await expect(page.locator('.tool.running')).toBeVisible();
    // Collapsed, the command only exists in the ellipsized title row.
    await expect(page.locator('pre.tool-input')).toHaveCount(0);
    await row.click();
    await expect(page.locator('pre.tool-input')).toContainText(command);
    // Completion still replaces the card with its output.
    await expect(page.locator('pre.tool-output')).toContainText('finished',{timeout:15000});
  } finally {await fixture.close();}
});

test('long single-line output collapses and expands again', async ({page})=>{
  const command="printf 'x%.0s' $(seq 1 2000)";
  const fixture=await startFixture({respond:async(turn,res)=>{
    const send=sse(res);
    const ran=turn.messages.some(message=>message.role==='tool');
    if (!ran) {
      send({role:'assistant',tool_calls:[{index:0,id:'bash-1',type:'function',function:{name:'bash',arguments:JSON.stringify({command})}}]});
      send({},'tool_calls');
    } else {
      send({role:'assistant',content:'The command finished.'});
      send({},'stop');
    }
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('run the wide command');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');

    const output=page.locator('pre.tool-output').first();
    await expect(output).toBeVisible();
    const collapsed=(await output.textContent()).length;
    expect(collapsed).toBeLessThanOrEqual(400);
    const more=page.getByRole('button',{name:'Show more'});
    await expect(more).toBeVisible();
    await more.click();
    await expect(output).toHaveText('x'.repeat(2000));
  } finally {await fixture.close();}
});
