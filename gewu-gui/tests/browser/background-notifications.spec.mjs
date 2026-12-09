import {expect,test} from '@playwright/test';
import {readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

const text=message=>typeof message.content==='string'?message.content:(message.content??[]).map(part=>part.text??'').join('');
const completionRequests=fixture=>fixture.requests.filter(turn=>turn.messages.some(message=>message.role==='user'&&text(message).startsWith('Background bash ')));
function respond(command, extra={}) {
  return (turn,res)=>{
    const user=turn.messages.findLastIndex(message=>message.role==='user');
    const asked=text(turn.messages[user]);
    const ran=turn.messages.slice(user+1).some(message=>message.role==='tool');
    const tool=asked.includes('start job')&&!ran;
    const delta=tool ? {tool_calls:[{index:0,id:'job',type:'function',function:{name:'bash',arguments:JSON.stringify({command,run_in_background:true,...extra})}}]} : {content:asked.startsWith('Background bash ')?'Continued after background completion.':'Parent is free'};
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [d,reason] of [[delta,null],[{},tool?'tool_calls':'stop']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    res.end('data: [DONE]\n\n');
  };
}
async function start(page,fixture,waitForIdle=true) {
  await page.goto(fixture.url);
  await expect(page.locator('#transcript')).toContainText('connected');
  const prompt=page.getByRole('textbox',{name:'Message'});
  await expect(prompt).toBeEnabled();
  await prompt.fill('start job');
  await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();await prompt.press('Enter');
  if(waitForIdle) await expect(page.getByText('Parent is free',{exact:true})).toBeVisible();
}
const gated='printf before; while [ ! -f release ]; do sleep .02; done; printf after';

test('two read-only observers both see the same completion',async({page,context})=>{
  const fixture=await startFixture({respond:respond(gated)});
  const other=await context.newPage();
  try {
    await start(page,fixture);
    await other.goto(fixture.url);
    await expect(other.getByText('Parent is free',{exact:true})).toBeVisible();
    await writeFile(join(fixture.root,'release'),'go');
    await expect(page.locator('[data-bash-completion]')).toContainText('succeeded');
    await expect(other.locator('[data-bash-completion]')).toContainText('succeeded');
    await expect(page.getByText('Continued after background completion.',{exact:true})).toHaveCount(1);
    await expect(other.getByText('Continued after background completion.',{exact:true})).toHaveCount(1);
    expect(completionRequests(fixture)).toHaveLength(1);
    expect(fixture.requests).toHaveLength(3);
  } finally {await other.close();await fixture.close();}
});

test('completion reaches another open conversation and clicking it opens the original output',async({page})=>{
  const fixture=await startFixture({respond:respond(gated)});
  try {
    await start(page,fixture);
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await writeFile(join(fixture.root,'release'),'go');
    const notice=page.locator('[data-bash-completion]');
    await expect(notice).toContainText('succeeded');
    await expect.poll(()=>completionRequests(fixture).length).toBe(1);
    await notice.click();
    await expect(page.getByRole('dialog',{name:'Bash job'}).locator('pre')).toHaveText('beforeafter');
    await expect(page.locator('[data-session-workspace-group="cwd"] .session-row.active')).toHaveCount(1);
    await expect(page.getByText('Continued after background completion.',{exact:true})).toHaveCount(1);
    expect(fixture.requests).toHaveLength(3);
  } finally {await fixture.close();}
});

test('completion while disconnected is replayed and reload does not repeat a rendered notice',async({page})=>{
  const fixture=await startFixture({respond:respond(gated)});
  try {
    await start(page,fixture);
    await page.goto('about:blank');
    await writeFile(join(fixture.root,'release'),'go');
    await expect.poll(()=>completionRequests(fixture).length).toBe(1);
    await page.goto(fixture.url);
    await expect(page.locator('[data-bash-completion]')).toContainText('succeeded');
    await expect(page.getByText('Continued after background completion.',{exact:true})).toHaveCount(1);
    await page.reload();
    await expect(page.locator('[data-job-status]')).toHaveText('succeeded');
    await expect(page.locator('[data-bash-completion]')).toHaveCount(0);
    await expect(page.getByText('Continued after background completion.',{exact:true})).toHaveCount(1);
    expect(fixture.requests).toHaveLength(3);
  } finally {await fixture.close();}
});

test('Close keeps saved history, stays closed after reload and drains the owned process',async({page})=>{
  const fixture=await startFixture({respond:respond(`echo $$ > owned.pid; ${gated}`)});
  try {
    await start(page,fixture);
    const tab=await page.locator('[data-session-tab]').first().getAttribute('data-session-tab');
    await expect.poll(()=>readFile(join(fixture.root,'owned.pid'),'utf8').catch(()=>'' )).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'owned.pid'),'utf8'));
    await page.locator(`[data-session-close="${tab}"]`).click();
    await expect.poll(()=>{try{process.kill(pid,0);return false;}catch(error){return error.code==='ESRCH';}}).toBe(true);
    await writeFile(join(fixture.root,'release'),'go');
    await page.reload();
    await expect(page.getByText('Parent is free',{exact:true})).toHaveCount(0);
    await expect(page.locator('[data-bash-completion]')).toHaveCount(0);
    expect(fixture.requests).toHaveLength(2);
    expect(completionRequests(fixture)).toHaveLength(0);
  } finally {await fixture.close();}
});

for (const [status,command,extra] of [['failed','printf failure; exit 7',{}],['timed_out','printf deadline; sleep 60',{timeout:150}]]) {
  test(`${status} completion reaches the agent and inspection adds no provider call`,async({page})=>{
    const fixture=await startFixture({respond:respond(command,extra)});
    try {
      await start(page,fixture,false);
      await expect(page.locator('[data-bash-completion]')).toContainText(status.replaceAll('_',' '));
      await expect(page.getByText('Continued after background completion.',{exact:true})).toHaveCount(1);
      expect(completionRequests(fixture)).toHaveLength(1);
      const calls=fixture.requests.length;
      await page.locator('[data-bash-completion]').click();
      await expect(page.getByRole('dialog',{name:'Bash job'}).getByRole('status')).toContainText(status);
      expect(fixture.requests).toHaveLength(calls);
    } finally {await fixture.close();}
  });
}
