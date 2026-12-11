import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';

const lines=(from,to)=>Array.from({length:to-from},(_,i)=>`reasoning step ${from+i}`).join('\n')+'\n';
const atBottom=body=>body.scrollHeight-body.scrollTop-body.clientHeight<2;

test('streaming reasoning keeps the expanded thought scroller in place and follows at the bottom',async({page})=>{
  const gates=[];
  const gate=()=>new Promise(resolve=>gates.push(resolve));
  const release=()=>gates.shift()();
  const fixture=await startFixture({async respond(turn,res) {
    res.writeHead(200,{'content-type':'text/event-stream'});
    const send=(delta,reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`);
    send({reasoning_content:lines(0,60)});
    await gate();
    send({reasoning_content:lines(60,120)});
    await new Promise(resolve=>setTimeout(resolve,250));
    await gate();
    send({reasoning_content:lines(120,180)});
    send({content:'Answer after reasoning.'});
    send({},'stop');
    res.end('data: [DONE]\n\n');
  }});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Think out loud');
    await prompt.press('Enter');
    const toggle=page.locator('.block.thought .thought-toggle');
    await expect(toggle).toHaveCount(1);
    await expect(toggle).toContainText('Thinking');
    await toggle.click();
    const body=page.locator('.block.thought .thought-body');
    await expect(body).toContainText('reasoning step 59');
    await expect.poll(()=>body.evaluate(node=>node.scrollHeight-node.clientHeight)).toBeGreaterThan(240);
    expect(await body.evaluate(node=>node.scrollTop)).toBe(0);
    await body.evaluate(node=>{node.scrollTop=120;});
    await expect.poll(()=>body.evaluate(node=>node.scrollTop)).toBe(120);
    await expect.poll(()=>gates.length).toBe(1);
    release();
    await expect(body).toContainText('reasoning step 119');
    expect(await body.evaluate(node=>node.scrollTop)).toBe(120);
    await body.evaluate(node=>{node.scrollTop=node.scrollHeight;});
    await expect.poll(()=>body.evaluate(atBottom)).toBe(true);
    await expect.poll(()=>gates.length).toBe(1);
    release();
    await expect(body).toContainText('reasoning step 179');
    await expect.poll(()=>body.evaluate(atBottom)).toBe(true);
    await expect(page.getByText('Answer after reasoning.',{exact:true})).toBeVisible();
    await toggle.click();
    await expect(body).toHaveCount(0);
    await toggle.click();
    await expect(body).toContainText('reasoning step 179');
    expect(await body.evaluate(node=>node.scrollTop)).toBe(0);
    expect(gates).toHaveLength(0);
    await page.screenshot({path:test.info().outputPath('thought-stream-1440.png')});
  } finally {
    for (const resolve of gates.splice(0)) resolve();
    await fixture.close();
  }
});
