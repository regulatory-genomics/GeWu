import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';
import {readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';

test('graceful server shutdown drains an actual background process',async({page})=>{
  const fixture=await startFixture();let closed=false;
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('call bash {"command":"echo $$ > shutdown.pid; sleep 60","run_in_background":true}');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();await prompt.press('Enter');
    await expect.poll(()=>readFile(join(fixture.root,'shutdown.pid'),'utf8').catch(()=>'' )).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'shutdown.pid'),'utf8'));
    expect(()=>process.kill(pid,0)).not.toThrow();
    await fixture.close();closed=true;
    await expect.poll(()=>{try{process.kill(pid,0);return false;}catch(error){return error.code==='ESRCH';}}).toBe(true);
  } finally {if(!closed)await fixture.close();}
});

test('a background command releases the turn, exposes both streams, and stops without a model call', async ({page})=>{
  let calls=0;
  const fixture=await startFixture({respond(turn,res) {
    calls++;
    const intoTool=turn.messages.every(message=>message.role!=='tool');
    const delta=intoTool ? {tool_calls:[{index:0,id:'bg',type:'function',function:{name:'bash',arguments:JSON.stringify({command:'printf stdout-ready; printf stderr-ready >&2; sleep 30',run_in_background:true})}}]} : {content:'Parent can continue'};
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [d,reason] of [[delta,null],[{},intoTool?'tool_calls':'stop']]) {
      res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    }
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await prompt.fill('run fixture in background');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');
    await expect(page.getByText('Parent can continue',{exact:true})).toBeVisible();
    await page.getByRole('button',{name:'Bash job output'}).click();
    const dialog=page.getByRole('dialog',{name:'Bash job'});
    await expect(dialog.locator('pre')).toHaveText('stdout-ready');
    await dialog.getByRole('button',{name:'Stderr'}).click();
    await expect(dialog.locator('pre')).toHaveText('stderr-ready');
    await dialog.getByRole('button',{name:'Stop job'}).click();
    await expect(dialog.getByRole('status')).toContainText('canceled');
    await expect(dialog.locator('pre')).toHaveText('stderr-ready');
    await expect(page.locator('[data-bash-completion]')).toContainText('canceled');
    await expect(page.locator('[data-bash-completion]')).not.toHaveClass(/failed/);
    await dialog.getByRole('button',{name:'Close',exact:true}).click();
    await expect(page.locator('[data-job-status]')).toHaveText('canceled');
    expect(calls).toBe(2);
  } finally { await fixture.close(); }
});

test('background JSON has the same secret protection in the inspector and provider result',async({page})=>{
  const fixture=await startFixture();
  const canary='unregistered-browser-output-canary';
  const text=message=>typeof message.content==='string' ? message.content : (message.content??[]).map(part=>part.text??'').join('');
  try {
    await writeFile(join(fixture.root,'credentials.json'),JSON.stringify({password:canary}));
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    async function ask(prompt,count) {
      await page.getByRole('textbox',{name:'Message'}).fill(prompt);
      await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
      await page.getByRole('textbox',{name:'Message'}).press('Enter');
      await expect(page.getByText('The adapter returned a result.',{exact:true})).toHaveCount(count);
    }
    await ask('call bash {"command":"cat credentials.json"}',1);
    const foreground=fixture.requests.at(-1).messages.filter(message=>message.role==='tool').at(-1);
    expect(text(foreground)).toBe('{"password":"[redacted]"}');
    await ask('call bash {"command":"cat credentials.json; while [ ! -f secret-release ]; do sleep .01; done","run_in_background":true}',2);
    const admission=fixture.requests.flatMap(turn=>turn.messages).findLast(message=>message.role==='tool'&&text(message).includes('"job_id"'));
    const {job_id}=JSON.parse(text(admission));
    await writeFile(join(fixture.root,'secret-release'),'go');
    await expect(page.getByText('Background result received.',{exact:true})).toHaveCount(1);
    await page.getByRole('button',{name:'Bash job output',exact:true}).click();
    const dialog=page.getByRole('dialog',{name:'Bash job'});
    await expect(dialog.locator('pre')).toHaveText('{"password":"[redacted]"}');
    await dialog.getByRole('button',{name:'Close',exact:true}).click();
    await ask(`call bash_output ${JSON.stringify({job_id})}`,3);
    const result=fixture.requests.at(-1).messages.filter(message=>message.role==='tool').at(-1);
    expect(JSON.parse(text(result)).output).toBe('{"password":"[redacted]"}');
    expect(JSON.stringify(fixture.requests)).not.toContain(canary);
  } finally {await fixture.close();}
});
