import {expect,test} from '@playwright/test';
import {readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

function respondWith(commands) {
  return (turn,res)=>{
    const first=turn.messages.every(message=>message.role!=='tool');
    const completion=turn.messages.some(message=>message.role==='user'&&JSON.stringify(message.content).includes('Background bash '));
    const delta=first ? {tool_calls:commands.map((command,index)=>({index,id:`foreground-${index}`,type:'function',function:{name:'bash',arguments:JSON.stringify(typeof command==='string'?{command}:command)}}))} : {content:completion?'Parent continued after completion':'Parent can continue'};
    res.writeHead(200,{'content-type':'text/event-stream'});
    for(const [d,reason] of [[delta,null],[{},first?'tool_calls':'stop']]) {
      res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    }
    res.end('data: [DONE]\n\n');
  };
}

async function ask(page,fixture) {
  await fixture.restoreWorkspace(page);
  await expect(page.locator('#transcript')).toContainText('connected');
  const prompt=page.getByRole('textbox',{name:'Message'});
  await prompt.fill('run a foreground command');
  await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
  await prompt.press('Enter');
}

test('moving foreground Bash releases the turn with the same process and continuous output',async({page})=>{
  const fixture=await startFixture({respond:respondWith([
    "echo $$ > foreground.pid; echo start >> starts; printf stdout-before; printf stderr-before >&2; while [ ! -f release ]; do sleep .02; done; printf stdout-after; printf stderr-after >&2; sleep 30",
  ])});
  const detachRequests=[];
  page.on('websocket',socket=>socket.on('framesent',frame=>{
    const message=JSON.parse(frame.payload);
    if(message.op==='bash_detach') detachRequests.push(message);
  }));
  try {
    await ask(page,fixture);
    const button=page.getByRole('button',{name:'Move to background',exact:true});
    await expect(button).toBeEnabled();
    await expect.poll(async()=>readFile(join(fixture.root,'foreground.pid'),'utf8').catch(()=>'' )).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'foreground.pid'),'utf8'));
    await button.click();
    await expect(page.getByText('Parent can continue',{exact:true})).toBeVisible();
    await expect(button).toHaveCount(0);
    expect(()=>process.kill(pid,0)).not.toThrow();
    expect(await readFile(join(fixture.root,'starts'),'utf8')).toBe('start\n');
    expect(detachRequests).toHaveLength(1);
    await page.getByRole('button',{name:'Bash job output',exact:true}).click();
    const dialog=page.getByRole('dialog',{name:'Bash job',exact:true});
    await expect(dialog.locator('pre')).toHaveText('stdout-before');
    await writeFile(join(fixture.root,'release'),'go');
    await expect(dialog.locator('pre')).toHaveText('stdout-beforestdout-after');
    await dialog.getByRole('button',{name:'Stderr',exact:true}).click();
    await expect(dialog.locator('pre')).toHaveText('stderr-beforestderr-after');
    await dialog.getByRole('button',{name:'Stop job',exact:true}).click();
    await expect(dialog.getByRole('status')).toContainText('canceled');
    await dialog.getByRole('button',{name:'Close',exact:true}).click();
    await expect(page.locator('[data-job-status]')).toHaveText('canceled');
    expect(fixture.requests).toHaveLength(2);
  } finally {await fixture.close();}
});

test('a promoted command completes once and resumes its idle owner in another conversation',async({page})=>{
  const fixture=await startFixture({respond:respondWith([
    'echo $$ > foreground.pid; echo start >> starts; while [ ! -f release ]; do sleep .01; done; printf accepted',
  ])});
  try {
    await ask(page,fixture);
    await expect.poll(()=>readFile(join(fixture.root,'foreground.pid'),'utf8').catch(()=>'')).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'foreground.pid'),'utf8'));
    await page.getByRole('button',{name:'Move to background',exact:true}).click();
    await expect(page.getByText('Parent can continue',{exact:true})).toBeVisible();
    expect(()=>process.kill(pid,0)).not.toThrow();
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await writeFile(join(fixture.root,'release'),'go');
    await page.locator('[data-bash-completion]').filter({hasText:'succeeded'}).click();
    await expect(page.getByRole('dialog',{name:'Bash job'}).locator('pre')).toHaveText('accepted');
    await expect(page.getByText('Parent continued after completion',{exact:true})).toHaveCount(1);
    expect(await readFile(join(fixture.root,'starts'),'utf8')).toBe('start\n');
    expect(fixture.requests).toHaveLength(3);
  } finally {await fixture.close();}
});

test('detach then parent interrupt and reload keeps the original card linked to the surviving job',async({page})=>{
  const fixture=await startFixture({respond:respondWith([
    "echo $$ > first.pid; printf 'retained-first\\n'; sleep 30",
    'echo $$ > second.pid; printf other-blocking-call; sleep 30',
  ])});
  try {
    await ask(page,fixture);
    await page.locator('.tool-summary').click();
    await expect(page.getByRole('button',{name:'Move to background',exact:true})).toHaveCount(2);
    const button=page.getByRole('button',{name:'Move to background',exact:true}).first();
    const invocation=await button.getAttribute('data-bash-detach');
    await button.click();
    await expect(page.getByRole('button',{name:'Bash job output',exact:true})).toHaveCount(1);
    await page.getByRole('button',{name:'Interrupt',exact:true}).click();
    await expect(page.getByRole('button',{name:'Interrupt',exact:true})).toBeHidden();
    await page.reload();
    await page.locator('.tool-summary').click();
    const original=page.locator('.tool').filter({has:page.locator(`[data-execution-id="${invocation}"]`)});
    await expect(original.getByRole('button',{name:'Bash job output',exact:true})).toBeVisible();
    await expect(page.getByRole('button',{name:'Move to background',exact:true})).toHaveCount(0);
    const pid=Number(await readFile(join(fixture.root,'first.pid'),'utf8'));
    expect(()=>process.kill(pid,0)).not.toThrow();
    await original.getByRole('button',{name:'Bash job output',exact:true}).click();
    const dialog=page.getByRole('dialog',{name:'Bash job',exact:true});
    await expect(dialog.locator('pre')).toHaveText('retained-first');
    await dialog.getByRole('button',{name:'Stop job',exact:true}).click();
    await expect(dialog.getByRole('status')).toContainText('canceled');
    expect(fixture.requests).toHaveLength(1);
  } finally {await fixture.close();}
});

test('a finished Bash loses its control while a sibling still runs',async({page})=>{
  const fixture=await startFixture({respond:respondWith([
    'while [ ! -f release ]; do sleep .02; done; printf finished',
    'printf sibling; sleep 30',
  ])});
  try {
    await ask(page,fixture);
    await page.locator('.tool-summary').click();
    const buttons=page.getByRole('button',{name:'Move to background',exact:true});
    await expect(buttons).toHaveCount(2);
    const invocation=await buttons.first().getAttribute('data-bash-detach');
    const finished=page.locator(`[data-bash-detach="${invocation}"]`);
    await writeFile(join(fixture.root,'release'),'go');
    await expect(finished).toHaveCount(0);
    await expect(buttons).toHaveCount(1);
    await expect(buttons).toBeEnabled();
    expect(fixture.requests).toHaveLength(1);
  } finally {await fixture.close();}
});

test('an in-flight detach stays disabled across rerenders and cannot update another tab',async({page})=>{
  const fixture=await startFixture({respond:respondWith(['printf source-tab; sleep 30'])});
  let forwardDetach;
  let requests=0;
  await page.routeWebSocket('**/ws',socket=>{
    const upstream=socket.connectToServer();
    socket.onMessage(message=>{
      if(JSON.parse(message).op==='bash_detach') {
        requests++;
        forwardDetach=()=>upstream.send(message);
      } else upstream.send(message);
    });
  });
  try {
    await ask(page,fixture);
    const source=await page.locator('[data-session-tab]').first().getAttribute('data-session-tab');
    const button=page.getByRole('button',{name:'Move to background',exact:true});
    await button.click();
    await expect(button).toBeDisabled();
    await page.locator('.tool-row').click();
    await expect(button).toBeDisabled();
    await button.evaluate(button=>button.click());
    expect(requests).toBe(1);
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('#transcript')).not.toContainText('source-tab');
    forwardDetach();
    await expect.poll(()=>fixture.requests.length).toBe(2);
    await expect(page.getByRole('button',{name:'Bash job output',exact:true})).toHaveCount(0);
    await page.locator(`[data-session-tab="${source}"]`).click();
    await page.getByRole('button',{name:'Bash job output',exact:true}).click();
    const dialog=page.getByRole('dialog',{name:'Bash job',exact:true});
    await expect(dialog.locator('pre')).toHaveText('source-tab');
    await dialog.getByRole('button',{name:'Stop job',exact:true}).click();
    await expect(dialog.getByRole('status')).toContainText('canceled');
  } finally {await fixture.close();}
});

test('background capacity rejection leaves the foreground control usable and reports the error',async({page})=>{
  const fixture=await startFixture({respond:respondWith([
    ...Array.from({length:3},(_,index)=>({command:`printf job-${index}; sleep 30`,run_in_background:true})),
    'printf still-foreground; sleep 30',
  ])});
  try {
    await ask(page,fixture);
    await page.locator('.tool-summary').click();
    await expect(page.getByRole('button',{name:'Bash job output',exact:true})).toHaveCount(3);
    const button=page.getByRole('button',{name:'Move to background',exact:true});
    await button.click();
    await expect(page.locator('#alerts')).toContainText('background_limit_reached');
    await expect(button).toBeEnabled();
    await expect(page.getByRole('button',{name:'Bash job output',exact:true})).toHaveCount(3);
    expect(fixture.requests).toHaveLength(1);
    await page.getByRole('button',{name:'Interrupt',exact:true}).click();
    await expect(page.getByRole('button',{name:'Interrupt',exact:true})).toBeHidden();
  } finally {await fixture.close();}
});
