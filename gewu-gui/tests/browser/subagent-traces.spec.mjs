import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';
import {readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';

function finish(res,delta) {
  res.writeHead(200,{'content-type':'text/event-stream'});
  for (const [d,reason] of [[delta,null],[{},delta.tool_calls?'tool_calls':'stop']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
  res.end('data: [DONE]\n\n');
}

test('explicit task cancellation stops its command and deliberate continuation repairs saved history',async({page},testInfo)=>{
  const fixture=await startFixture({respond(turn,res){
    const user=turn.messages.findLastIndex(message=>message.role==='user');
    const content=turn.messages[user]?.content;
    const asked=typeof content==='string'?content:(content??[]).map(part=>part.text??'').join('');
    if (asked.startsWith('Background task ')) {finish(res,{content:'parent completed'});return;}
    if (asked.includes('child work')) {
      if (asked.includes('resumed')) finish(res,{content:'Resumed after cancellation'});
      else finish(res,{tool_calls:[{index:0,id:'child-bash',type:'function',function:{name:'bash',arguments:JSON.stringify({command:'echo $$ > child.pid; echo start >> child.starts; sleep 60'})}}]});
    } else if (turn.messages.slice(user+1).some(message=>message.role==='tool')) finish(res,{content:'parent completed'});
    else {
      const resumed=/resume ([a-f0-9-]{36})/.exec(asked);
      finish(res,{tool_calls:[{index:0,id:'review',type:'function',function:{name:'task',arguments:JSON.stringify({description:'Cancelable review',prompt:resumed?'resumed child work':'child work',subagent_type:'general',...(resumed?{task_id:resumed[1]}:{})})}}]});
    }
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('start cancelable review');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();await prompt.press('Enter');
    await expect.poll(()=>readFile(join(fixture.root,'child.pid'),'utf8').catch(()=>'' )).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'child.pid'),'utf8'));
    const inspect=page.getByRole('button',{name:'View subagent',exact:true});
    const child=JSON.parse(await inspect.getAttribute('data-observe')).child_session_id;
    await expect(page.getByText('parent completed',{exact:true})).toBeVisible();
    await inspect.click();
    const childView=page.locator('#transcript');
    await page.getByRole('button',{name:'Stop task',exact:true}).click();
    await expect.poll(()=>{try{process.kill(pid,0);return false;}catch(error){return error.code==='ESRCH';}}).toBe(true);
    await expect(page.locator('#status')).toContainText('cancelled');
    expect(fixture.requests).toHaveLength(3);
    await page.keyboard.press('Escape');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
    await prompt.fill(`resume ${child}`);
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();await prompt.press('Enter');
    await expect.poll(()=>fixture.requests.filter(turn=>JSON.stringify(turn.messages.filter(message=>message.role==='user').at(-1)?.content).includes('resumed child work')).length).toBe(1);
    await expect(page.getByText('parent completed',{exact:true}).last()).toBeVisible();
    expect(await readFile(join(fixture.root,'child.starts'),'utf8')).toBe('start\n');
    const resumed=fixture.requests.find(turn=>JSON.stringify(turn.messages.filter(message=>message.role==='user').at(-1)?.content).includes('resumed child work'));
    expect(resumed.messages.some(message=>message.role==='tool'&&message.tool_call_id==='child-bash'&&JSON.stringify(message.content).includes('Interrupted'))).toBe(true);
    await page.getByRole('button',{name:'View subagent',exact:true}).last().click();
    await expect(childView).toContainText('Resumed after cancellation');
    expect(fixture.requests.filter(turn=>turn.messages.some(message=>message.role==='user'&&JSON.stringify(message.content).includes('resumed child work')))).toHaveLength(1);
  } catch(error) {
    const path=testInfo.outputPath('provider-requests.json');
    await writeFile(path,JSON.stringify(fixture.requests,null,2));
    await testInfo.attach('provider-requests', {path,contentType:'application/json'});
    throw error;
  } finally {await fixture.close();}
});

test('a failed child remains inspectable without a new provider request',async({page})=>{
  const fixture=await startFixture({respond(turn,res){
    const asked=JSON.stringify(turn.messages.filter(message=>message.role==='user').at(-1)?.content);
    if (asked.includes('reject this review')) {res.writeHead(400,{'content-type':'application/json'}).end(JSON.stringify({error:{message:'review rejected fixture',type:'invalid_request_error'}}));return;}
    finish(res,turn.messages.some(message=>message.role==='tool') ? {content:'parent saw failure'} : {tool_calls:[{index:0,id:'failed-review',type:'function',function:{name:'task',arguments:JSON.stringify({description:'Failing review',prompt:'reject this review',subagent_type:'explore'})}}]});
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('start failing review');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();await prompt.press('Enter');
    await expect(page.locator('.activity').filter({hasText:'failed'})).toBeVisible();
    await expect(page.getByText('parent saw failure',{exact:true}).last()).toBeVisible();
    const count=fixture.requests.length;
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#transcript')).toContainText('reject this review');
    await expect(page.locator('#status')).toContainText('review rejected fixture');
    await expect(page.locator('#status')).toContainText('idle');
    expect(fixture.requests).toHaveLength(count);
  } finally {await fixture.close();}
});

test('the parent can inspect a saved child without running it again', async ({page})=>{
  const fixture=await startFixture({respond(turn,res) {
    const user=JSON.stringify(turn.messages.filter(m=>m.role==='user').at(-1));
    const child=user.includes('inspect child fixture');
    const done=turn.messages.some(m=>m.role==='tool');
    const delta=child ? {content:'child evidence'} : done ? {content:'parent finished'} : {
      tool_calls:[{index:0,id:'child-call',type:'function',function:{name:'task',arguments:JSON.stringify({description:'Inspect fixture',prompt:'inspect child fixture',subagent_type:'explore'})}}],
    };
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [d,reason] of [[delta,null],[{},delta.tool_calls?'tool_calls':'stop']]) {
      res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    }
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('delegate fixture');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');
    await expect(page.locator('.activity').filter({hasText:'Task reported'})).toBeVisible();
    await expect(page.getByText('parent finished',{exact:true}).last()).toBeVisible();
    const requests=fixture.requests.length;
    expect(fixture.requests.filter(turn=>turn.messages.some(message=>message.role==='user'&&JSON.stringify(message.content).includes('inspect child fixture')))).toHaveLength(1);
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('[data-open-child]').filter({hasText:'Inspect fixture'})).toHaveCount(1);
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await expect(page.locator('[data-open-child]').filter({hasText:'Inspect fixture'})).toBeHidden();
    await page.locator('.children-toggle').click();
    await expect(page.locator('[data-open-child]').filter({hasText:'Inspect fixture'})).toBeVisible();
    const childView=page.locator('#transcript');
    await expect(childView.getByText('child evidence',{exact:true})).toBeVisible();
    await expect(page.locator('#status')).toContainText('local/fixture');
    await expect(prompt).toBeEnabled();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
    // Returning keeps the child summary loaded and expanded in the tree.
    await expect(page.locator('[data-open-child]')).toHaveCount(1);
    await expect(page.locator('[data-open-child]')).toBeVisible();
    await expect(prompt).toBeEnabled();
    await page.getByRole('button',{name:'View subagent'}).first().click();
    await expect(childView.getByText('child evidence',{exact:true})).toBeVisible();
    expect(fixture.requests.length).toBe(requests);
  } finally {await fixture.close();}
});

test('live child output can be followed without restarting or canceling the child', async ({page})=>{
  let release;
  const hold = new Promise(resolve=>{release=resolve;});
  const fixture=await startFixture({async respond(turn,res) {
    const user=JSON.stringify(turn.messages.filter(m=>m.role==='user').at(-1));
    const child=user.includes('live child fixture');
    const first=!child && !turn.messages.some(m=>m.role==='tool');
    res.writeHead(200,{'content-type':'text/event-stream'});
    const send=(delta,reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`);
    if (child) {
      send({content:'live child fragment.'});
      await hold;
      send({content:' Final result.'});
    } else if (first) {
      send({tool_calls:[{index:0,id:'live-1',type:'function',function:{name:'task',arguments:JSON.stringify({description:'Live fixture',prompt:'live child fixture',subagent_type:'explore'})}}]});
    } else send({content:'parent completed'});
    send({},first?'tool_calls':'stop');
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await prompt.fill('start live probe');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');
    await page.getByRole('button',{name:'View subagent'}).first().click();
    const childView=page.locator('#transcript');
    await expect(childView).toContainText('live child fragment');
    expect(fixture.requests.length).toBe(3);
    await page.keyboard.press('Escape');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
    release();
    await expect(page.locator('.activity').filter({hasText:'Task reported'})).toBeVisible();
    await expect(page.getByText('parent completed',{exact:true}).last()).toBeVisible();
    await page.getByRole('button',{name:'View subagent'}).first().click();
    await expect(childView.getByText('live child fragment. Final result.',{exact:true})).toBeVisible();
    expect(fixture.requests.length).toBe(4);
  } finally {release(); await fixture.close();}
});
