import {expect,test} from '@playwright/test';
import {readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {confirmDelete,startFixture} from './fixtures.mjs';

const text=m=>typeof m.content==='string'?m.content:(m.content??[]).map(p=>p.text??'').join('');
const call=(name,args,id)=>({tool_calls:[{index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}}]});
function finish(res,delta) {
  res.writeHead(200,{'content-type':'text/event-stream'});
  for(const [d,reason] of [[delta,null],[{},delta.tool_calls?'tool_calls':'stop']])
    res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
  res.end('data: [DONE]\n\n');
}

test('shared child view preserves drafts and selection, accepts busy follow-up, detaches on Close and explicitly stops only its task',async({page},info)=>{
  let release;
  const gate=new Promise(resolve=>{release=resolve;});
  const errors=[];
  page.on('pageerror',error=>errors.push(error.message));
  const fixture=await startFixture({async respond(turn,res) {
    const child=turn.messages.some(m=>m.role==='user'&&text(m).startsWith('TREE_CHILD'));
    const ran=turn.messages.some(m=>m.role==='tool');
    if(child&&!ran) {
      res.writeHead(200,{'content-type':'text/event-stream'});
      const send=(delta,reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`);
      send({content:'Shared live child evidence.'});
      await gate;
      send(call('bash',{command:'echo $$ > tree-child.pid; echo start >> tree-child.starts; sleep 60',run_in_background:true},'child-bash'));
      send({},'tool_calls');res.end('data: [DONE]\n\n');
    } else if(child) finish(res,{content:'Child waiting on its Bash job.'});
    else finish(res,ran?{content:'Parent remains independent.'}:call('task',{description:'Tree child',prompt:'TREE_CHILD do a managed check',subagent_type:'general'},'delegate'));
  }});
  try {
    await page.setViewportSize({width:1440,height:900});
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Delegate a tree child');await prompt.press('Enter');
    await expect(page.getByText('Parent remains independent.',{exact:true})).toBeVisible();
    await prompt.fill('Parent unsent draft');
    await prompt.evaluate(node=>node.setSelectionRange(3,9));
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toBeVisible();
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await page.locator('.children-toggle').click();
    await expect(page.locator('.child-heartbeat')).toHaveCount(1);
    await expect(page.locator('.child-badge')).toHaveCount(0);
    await expect(page.locator('#observation')).toHaveCount(0);
    await expect(page.locator('#transcript')).toContainText('Shared live child evidence.');
    await expect(page.locator('[data-mode], [data-model-picker], [data-effort-picker]')).toHaveCount(0);
    const calls=fixture.requests.length;
    await prompt.fill('Child follow-up while busy');
    await prompt.press('Enter');
    await expect(prompt).toHaveValue('');
    expect(fixture.requests).toHaveLength(calls);
    await prompt.fill('Child unsent draft');
    await prompt.evaluate(node=>node.setSelectionRange(2,7));
    await page.getByRole('button',{name:'Return to parent',exact:true}).click();
    await expect(prompt).toHaveValue('Parent unsent draft');
    expect(await prompt.evaluate(node=>[node.selectionStart,node.selectionEnd])).toEqual([3,9]);
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(prompt).toHaveValue('Child unsent draft');
    expect(await prompt.evaluate(node=>[node.selectionStart,node.selectionEnd])).toEqual([2,7]);
    await page.getByRole('button',{name:'Close child view',exact:true}).click();
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
    release();
    await expect.poll(()=>readFile(join(fixture.root,'tree-child.pid'),'utf8').catch(()=>'')).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'tree-child.pid'),'utf8'));
    expect(()=>process.kill(pid,0)).not.toThrow();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#status')).toContainText('waiting');
    await expect(page.locator('#transcript [data-observe], #transcript [data-bash-detach]')).toHaveCount(0);
    await page.getByRole('button',{name:'Stop task',exact:true}).click();
    await expect(page.locator('#status')).toContainText('cancelled');
    await expect(page.locator('.child-heartbeat')).toHaveCount(0);
    await expect.poll(()=>{try{process.kill(pid,0);return false;}catch(e){return e.code==='ESRCH';}}).toBe(true);
    await prompt.fill('Another child draft');
    await page.keyboard.press('Escape');
    await expect(prompt).toHaveValue('Parent unsent draft');
    expect(await readFile(join(fixture.root,'tree-child.starts'),'utf8')).toBe('start\n');
    const count=fixture.requests.length;
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(prompt).toHaveValue('Another child draft');
    expect(fixture.requests).toHaveLength(count);
    await page.screenshot({path:info.outputPath('session-tree-desktop.png')});
    await page.setViewportSize({width:390,height:844});
    await expect(page.locator('#session-sidebar')).toBeHidden();
    await expect(page.locator('#drawer-backdrop')).toBeHidden();
    expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    await page.screenshot({path:info.outputPath('session-tree-mobile.png')});
    expect(errors).toEqual([]);
  } catch(error) {throw Error(`${error}\n${fixture.log()}`);}
  finally {release();await fixture.close();}
});

test('child summaries start collapsed behind a plus toggle',async({page})=>{
  const fixture=await startFixture({respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&text(m)==='TOGGLE_CHILD');
    const ran=turn.messages.some(m=>m.role==='tool');
    if(child) finish(res,{content:'Toggle child ready'});
    else finish(res,ran?{content:'Toggle parent ready'}:call('task',{description:'Toggle child',prompt:'TOGGLE_CHILD',subagent_type:'explore'},'toggle-child'));
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Toggle root');await prompt.press('Enter');
    await expect(page.getByText('Toggle parent ready',{exact:true}).last()).toBeVisible();
    const toggle=page.locator('.children-toggle');
    const child=page.locator('[data-open-child]');
    await expect(toggle).toHaveCount(1);
    await expect(toggle).toHaveAttribute('aria-expanded','false');
    await expect(toggle).toHaveText('+');
    await expect(child).toHaveCount(1);
    await expect(child).toBeHidden();
    await expect(page.locator('.child-heartbeat')).toHaveCount(0);
    await expect(page.locator('.child-badge')).toHaveCount(0);
    const rowGeometry=()=>page.evaluate(()=>{
      const row=document.querySelector('.session-list > .session-row:not(.child-row)');
      const toggle=row?.querySelector('.children-toggle');
      const select=row?.querySelector('.session-select');
      const label=row?.querySelector('.session-label');
      if(!row||!toggle||!select||!label) return null;
      return {
        row:row.getBoundingClientRect().x,
        select:select.getBoundingClientRect().x,
        toggle:toggle.getBoundingClientRect().x,
        toggleRight:toggle.getBoundingClientRect().right,
        label:label.getBoundingClientRect().x,
      };
    });
    await expect.poll(rowGeometry).not.toBeNull();
    const before=await rowGeometry();
    expect(Math.abs(before.label-(await page.evaluate(()=>document.querySelector('.session-workspace-heading strong').getBoundingClientRect().x)))).toBeLessThanOrEqual(4);
    expect(before.toggle).toBeGreaterThanOrEqual(before.row);
    expect(before.toggle).toBeGreaterThanOrEqual(before.select);
    expect(before.toggleRight).toBeLessThanOrEqual(before.label);
    await toggle.click();
    await expect(toggle).toHaveAttribute('aria-expanded','true');
    await expect(toggle).toHaveText('−');
    await expect(child).toBeVisible();
    await expect(page.locator('[data-session-children]')).toHaveAttribute('data-children-loaded','true');
    await expect.poll(rowGeometry).not.toBeNull();
    expect((await rowGeometry()).label).toBe(before.label);
    await toggle.click();
    await expect(toggle).toHaveAttribute('aria-expanded','false');
    await expect(toggle).toHaveText('+');
    await expect(child).toBeHidden();
  } finally {await fixture.close();}
});

test('reload restores an explicitly open child view without creating a blank parent tab',async({page})=>{
  const fixture=await startFixture({respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&text(m)==='RESTORE_CHILD');
    const ran=turn.messages.some(m=>m.role==='tool');
    if(child) finish(res,{content:'Restored child evidence'});
    else finish(res,ran?{content:'Restore parent ready'}:call('task',{description:'Restore child',prompt:'RESTORE_CHILD',subagent_type:'explore'},'restore-child'));
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Restore root');await prompt.press('Enter');
    await expect(page.getByText('Restore parent ready',{exact:true}).last()).toBeVisible();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#transcript')).toContainText('Restored child evidence');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toBeVisible();
    const parents=await page.locator('[data-session-tab]').count();
    expect(parents).toBe(1);
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('Restored child evidence');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toBeVisible();
    await expect(page.locator('[data-session-tab]')).toHaveCount(parents);
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await expect(page.locator('[data-open-child]')).toHaveCount(1);
    await expect(page.locator('[data-open-child]')).toBeHidden();
    await page.locator('.children-toggle').click();
    await expect(page.locator('[data-open-child]')).toBeVisible();
    await page.getByRole('button',{name:'Return to parent',exact:true}).click();
    await expect(page.locator('#transcript')).toContainText('Restore parent ready');
  } finally {await fixture.close();}
});

test('an invalid saved child view falls back to its restored parent',async({page})=>{
  const fixture=await startFixture({respond(_turn,res){finish(res,{content:'Fallback parent ready'});}});
  try {
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Fallback root');await prompt.press('Enter');
    await expect(page.getByText('Fallback parent ready',{exact:true}).last()).toBeVisible();
    const db=new DatabaseSync(join(fixture.home,'test.db'));
    db.exec('PRAGMA busy_timeout = 10000');
    const owner=db.prepare('SELECT session_id FROM memory_messages LIMIT 1').get().session_id;
    db.close();
    const endpoint=await page.evaluate(async()=>(await(await fetch('/api/config')).json()).server);
    await page.evaluate(({endpoint,owner})=>sessionStorage.setItem(`gewu-open-views.v2:${endpoint}`,JSON.stringify({
      tabs:[
        {session_id:owner,workspace:'cwd',parent_session_id:null},
        {session_id:'not-a-saved-child',workspace:'cwd',parent_session_id:owner},
      ],
      active:1,
    })),{endpoint,owner});
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('Fallback parent ready');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
    await expect(page.locator('[data-session-tab]')).toHaveCount(1);
    await expect(page.locator('.children-toggle')).toHaveCount(0);
    await expect(page.locator('#alerts')).not.toContainText('Could not restore open views');
  } finally {await fixture.close();}
});

test('saved subsessions stay unloaded until expanded and collapse releases them',async({page})=>{
  const fixture=await startFixture({respond(_turn,res){finish(res,{content:'Lazy parent ready'});}});
  try {
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Lazy root');await prompt.press('Enter');
    await expect(page.getByText('Lazy parent ready',{exact:true}).last()).toBeVisible();
    const db=new DatabaseSync(join(fixture.home,'test.db'));
    db.exec('PRAGMA busy_timeout = 10000');
    const owner=db.prepare('SELECT session_id FROM memory_messages LIMIT 1').get().session_id;
    const child=db.prepare('INSERT INTO subagent_sessions(session_id,parent_session_id,description) VALUES (?,?,?)');
    const profile=db.prepare('INSERT INTO session_agents(session_id,agent) VALUES (?,?)');
    child.run('lazy-child-a',owner,'Lazy child alpha');
    child.run('lazy-child-b',owner,'Lazy child beta');
    profile.run('lazy-child-a','explore');
    profile.run('lazy-child-b','explore');
    db.prepare('INSERT INTO memory_messages(session_id,content) VALUES (?,?)')
      .run('lazy-child-a',JSON.stringify({role:'assistant',content:'Lazy child evidence',reasoning:null,replay:null,tool_calls:null}));
    db.close();
    await fixture.restart();await page.reload();
    await expect(page.locator('#transcript')).toContainText('Lazy root');
    const toggle=page.locator('.children-toggle');
    await expect(toggle).toHaveCount(1);
    await expect(toggle).toHaveText('+');
    await expect(page.locator('[data-open-child]')).toHaveCount(0);
    await toggle.click();
    await expect(page.locator('[data-session-children]')).toHaveAttribute('data-children-loaded','true');
    await expect(page.locator('[data-open-child]')).toHaveCount(2);
    await page.locator('[data-open-child]').filter({hasText:'Lazy child alpha'}).click();
    await expect(page.locator('#transcript')).toContainText('Lazy child evidence');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toBeVisible();
    await page.getByRole('button',{name:'Return to parent',exact:true}).click();
    await expect(page.locator('#transcript')).toContainText('Lazy parent ready');
    await expect(page.locator('[data-open-child]')).toHaveCount(2);
    await toggle.click();
    await expect(page.locator('[data-open-child]')).toHaveCount(0);
    await expect(toggle).toHaveText('+');
    await expect(page.locator('[data-session-children]')).toHaveAttribute('data-children-loaded','false');
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('Lazy parent ready');
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await expect(page.locator('[data-open-child]')).toHaveCount(0);
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
  } finally {await fixture.close();}
});

test('lazy saved-only child history joins a cross-page tool card without provider calls or duplicate rows',async({page},info)=>{
  let holdPage=false,releasePage,pageArrived;
  const pageHeld=new Promise(resolve=>{pageArrived=resolve;});
  await page.routeWebSocket('**/ws',socket=>{
    const server=socket.connectToServer();
    server.onMessage(message=>{
      if(holdPage&&JSON.parse(message).type==='transcript_merge') {
        holdPage=false;releasePage=()=>socket.send(message);pageArrived();return;
      }
      socket.send(message);
    });
  });
  const fixture=await startFixture({respond(_turn,res){finish(res,{content:'Parent saved session'});}});
  try {
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Saved history root');await prompt.press('Enter');
    await expect(page.getByText('Parent saved session',{exact:true})).toBeVisible();
    const db=new DatabaseSync(join(fixture.home,'test.db'));
    db.exec('PRAGMA busy_timeout = 10000');
    const owner=db.prepare('SELECT session_id FROM memory_messages LIMIT 1').get().session_id;
    db.prepare('INSERT INTO subagent_sessions(session_id,parent_session_id,description) VALUES (?,?,?)').run('saved-tree-child',owner,'explore');
    const insert=db.prepare('INSERT INTO memory_messages(session_id,content) VALUES (?,?)');
    insert.run('saved-tree-child',JSON.stringify({role:'user',content:[{type:'text',text:'Earlier public context\n'.repeat(6)}]}));
    insert.run('saved-tree-child',JSON.stringify({role:'assistant',content:null,reasoning:'PRIVATE_THOUGHT',replay:null,tool_calls:[{id:'pair',type:'function',function:{name:'read_file',arguments:'PRIVATE_ARGUMENTS'}}]}));
    insert.run('saved-tree-child',JSON.stringify({role:'tool',tool_call_id:'pair',invocation_id:'pair-invocation',tool_name:'read_file',content:'PAIR_RESULT',media:[]}));
    for(let index=0;index<99;index++) insert.run('saved-tree-child',JSON.stringify({role:'assistant',content:`saved row ${index}`,reasoning:null,replay:null,tool_calls:null}));
    // Saved parents reach a saved child through the recorded task link, not a sidebar list.
    insert.run(owner,JSON.stringify({role:'assistant',content:null,reasoning:null,replay:null,tool_calls:[{id:'dispatch',type:'function',function:{name:'task',arguments:'{}'}}]}));
    insert.run(owner,JSON.stringify({role:'tool',tool_call_id:'dispatch',invocation_id:'dispatch',tool_name:'task',content:'{"task_id":"saved-tree-child","status":"queued"}',media:[],execution_link:{kind:'task',id:{task_id:'saved-tree-child',input_id:'saved-input'}}}));
    db.close();
    const calls=fixture.requests.length;
    // The live server still holds this session in memory, so replay the rows
    // the way a restarted host would.
    await fixture.restart();
    await page.reload();
    await expect(page.locator('#transcript')).toContainText('Saved history root');
    const parentTranscript=page.locator('#transcript');
    await expect(parentTranscript).not.toContainText('PRIVATE_ARGUMENTS');
    await page.getByRole('button',{name:'View subagent',exact:true}).click();
    await expect(page.locator('[data-open-child]')).toHaveCount(1);
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await expect(page.locator('[data-open-child]')).toBeHidden();
    await page.locator('.children-toggle').click();
    await expect(page.locator('[data-open-child]')).toBeVisible();
    await expect(page.locator('#status')).toContainText('saved-only');
    await expect(page.locator('#send')).toBeDisabled();
    await expect(page.locator('#interrupt')).toBeHidden();
    await expect(page.locator('#transcript')).not.toContainText('PRIVATE_');
    holdPage=true;
    await page.locator('#transcript').evaluate(node=>{node.scrollTop=0;});
    await pageHeld;
    const anchor=await page.locator('#transcript').evaluate(node=>{
      const top=node.getBoundingClientRect().top;
      const first=[...node.querySelectorAll('[data-anchor]')].find(n=>n.getBoundingClientRect().bottom>top);
      return {
        key:first.dataset.anchor,offset:first.getBoundingClientRect().top-top,
        scrollTop:node.scrollTop,height:node.scrollHeight,
        sentinel:node.querySelector('.load-earlier')?.getBoundingClientRect().height,
      };
    });
    releasePage();
    await expect(page.locator('.tool-row')).toHaveCount(1);
    await expect(page.locator('.tool-row')).toContainText('{}');
    const after=await page.locator('#transcript').evaluate((node,key)=>{
      const first=[...node.querySelectorAll('[data-anchor]')].find(n=>n.dataset.anchor===key);
      return {offset:first.getBoundingClientRect().top-node.getBoundingClientRect().top,scrollTop:node.scrollTop,height:node.scrollHeight};
    },anchor.key);
    const geometry=info.outputPath('history-anchor.json');
    await writeFile(geometry,JSON.stringify({before:anchor,after}));
    await info.attach('history-anchor',{path:geometry,contentType:'application/json'});
    expect(Math.abs(after.offset-anchor.offset)).toBeLessThanOrEqual(1);
    await expect(page.locator('.block.user')).toHaveCount(1);
    await expect(page.locator('.block.assistant')).toHaveCount(99);
    await expect(page.locator('#transcript')).toContainText('saved row 98');
    await page.locator('.tool-row').click();
    await expect(page.locator('.tool-output')).toContainText('PAIR_RESULT');
    await expect(page.getByRole('button',{name:'Load earlier messages',exact:true})).toHaveCount(0);
    expect(fixture.requests).toHaveLength(calls);
    await page.getByRole('button',{name:'Return to parent',exact:true}).click();
    await expect(page.getByText('Parent saved session',{exact:true})).toBeVisible();
    expect(fixture.requests).toHaveLength(calls);
  } finally {await fixture.close();}
});

test('saved child summaries page directly without adding a default sidebar entry',async({page})=>{
  const fixture=await startFixture({respond(_turn,res){finish(res,{content:'Summary parent'});}});
  try {
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Summary root');await prompt.press('Enter');
    await expect(page.getByText('Summary parent',{exact:true})).toBeVisible();
    const db=new DatabaseSync(join(fixture.home,'test.db'));
    db.exec('PRAGMA busy_timeout = 10000');
    const owner=db.prepare('SELECT session_id FROM memory_messages LIMIT 1').get().session_id;
    const child=db.prepare('INSERT INTO subagent_sessions(session_id,parent_session_id,description) VALUES (?,?,?)');
    const profile=db.prepare('INSERT INTO session_agents(session_id,agent) VALUES (?,?)');
    for(let i=0;i<70;i++) {
      child.run(`summary-child-${i}`,owner,`Summary task ${i}`);
      profile.run(`summary-child-${i}`,'explore');
    }
    const insert=db.prepare('INSERT INTO memory_messages(session_id,content) VALUES (?,?)');
    insert.run('summary-child-69',JSON.stringify({role:'assistant',content:'Saved summary child',reasoning:null,replay:null,tool_calls:null}));
    insert.run(owner,JSON.stringify({role:'assistant',content:null,reasoning:null,replay:null,tool_calls:[{id:'summary',type:'function',function:{name:'task',arguments:'{}'}}]}));
    insert.run(owner,JSON.stringify({role:'tool',tool_call_id:'summary',invocation_id:'summary',tool_name:'task',content:'Saved task',media:[],execution_link:{kind:'task',id:{task_id:'summary-child-69',input_id:'summary-input'}}}));
    db.close();
    const calls=fixture.requests.length;
    await fixture.restart();await page.reload();
    await expect(page.locator('#transcript')).toContainText('Summary root');
    await expect(page.locator('[data-open-child]')).toHaveCount(0);
    await expect(page.getByRole('button',{name:'Earlier children',exact:true})).toHaveCount(0);
    await page.getByRole('button',{name:'View subagent',exact:true}).click();
    await expect(page.locator('#transcript')).toContainText('Saved summary child');
    await expect(page.locator('[data-open-child]')).toHaveCount(50);
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await expect(page.getByRole('button',{name:'Earlier children',exact:true})).toBeHidden();
    await page.locator('.children-toggle').click();
    await expect(page.getByRole('button',{name:'Earlier children',exact:true})).toBeVisible();
    await page.getByRole('button',{name:'Earlier children',exact:true}).click();
    await expect(page.locator('[data-open-child]')).toHaveCount(70);
    await expect(page.locator('[data-open-child="summary-child-0"]')).toContainText('Summary task 0');
    await expect(page.getByRole('button',{name:'Earlier children',exact:true})).toHaveCount(0);
    await page.getByRole('button',{name:'Close child view',exact:true}).click();
    await expect(page.locator('[data-open-child]')).toHaveCount(70);
    await expect(page.locator('[data-open-child]').first()).toBeVisible();
    expect(fixture.requests).toHaveLength(calls);
  } finally {await fixture.close();}
});

test('a delayed admission receipt cannot clear newer child text and generic child mutations are refused',async({page})=>{
  await page.clock.install();
  let releaseChild,releaseReceipt,seenReceipt;
  const childGate=new Promise(resolve=>{releaseChild=resolve;});
  const receiptSeen=new Promise(resolve=>{seenReceipt=resolve;});
  let selected=0,inject;
  const refusals=[];
  const submitted=[];
  const receipts=[];
  await page.routeWebSocket('**/ws',socket=>{
    const server=socket.connectToServer();
    inject=packet=>server.send(JSON.stringify(packet));
    socket.onMessage(message=>{
      const value=JSON.parse(message);
      if(value.op==='task'&&value.action.action==='submit') submitted.push(value.action.input_id);
      server.send(message);
    });
    server.onMessage(message=>{
      const value=JSON.parse(message);
      if(value.type==='tabs') selected=value.active;
      if(value.type==='error') refusals.push(value.message);
      if(value.type==='task_reply'&&value.accepted) {
        receipts.push(()=>socket.send(message));
        releaseReceipt=()=>{for(const release of receipts.splice(0)) release();};
        seenReceipt();return;
      }
      socket.send(message);
    });
  });
  const fixture=await startFixture({async respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&text(m)==='TREE_RECEIPT');
    if(child) {
      res.writeHead(200,{'content-type':'text/event-stream'});
      res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:{content:'Receipt gate child'},finish_reason:null}]})}\n\n`);
      await childGate;
      res.end(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:{},finish_reason:'stop'}]})}\n\ndata: [DONE]\n\n`);
    } else finish(res,turn.messages.some(m=>m.role==='tool')?{content:'Receipt parent'}:call('task',{description:'Receipt gate',prompt:'TREE_RECEIPT',subagent_type:'explore'},'receipt-child'));
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Receipt root');await prompt.press('Enter');
    await expect(page.getByText('Receipt parent',{exact:true})).toBeVisible();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#transcript')).toContainText('Receipt gate child');
    const calls=fixture.requests.length;
    await prompt.fill('Submitted follow-up');await prompt.press('Enter');
    await receiptSeen;
    await page.clock.fastForward(10001);
    await expect(page.locator('#send')).toBeEnabled();
    await prompt.press('Enter');
    await expect.poll(()=>submitted.length).toBe(2);
    await expect.poll(()=>receipts.length).toBe(2);
    expect(submitted[1]).toBe(submitted[0]);
    await prompt.fill('Typed after submission');
    await prompt.evaluate(node=>node.setSelectionRange(2,8));
    await page.getByRole('button',{name:'Return to parent',exact:true}).click();
    releaseReceipt();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(prompt).toHaveValue('Typed after submission');
    expect(await prompt.evaluate(node=>[node.selectionStart,node.selectionEnd])).toEqual([2,8]);
    for(const packet of [
      {op:'ask',tab:selected,prompt:'bypass'},
      {op:'interrupt',tab:selected},
      {op:'switch_workspace',tab:selected,workspace:'other'},
      {op:'revert_chat',tab:selected,block:0,undo:false},
      {op:'attach_files',files:[]},
      {op:'load_children',tab:selected,cursor:null},
      {op:'observe',tab:selected,request:999,query:{kind:'subagents',cursor:null}},
    ]) inject(packet);
    await expect.poll(()=>refusals.length).toBe(7);
    await expect(prompt).toHaveValue('Typed after submission');
    expect(fixture.requests).toHaveLength(calls);
    await expect(page.locator('#offline')).toBeHidden();
  } finally {releaseReceipt?.();releaseChild();await fixture.close();}
});

test('a missing Stop reply permits explicit retry and cannot lock Stop on a continued child',async({page})=>{
  await page.clock.install();
  const gates=new Set(),cancellations=[],held=[];
  let hold=true;
  await page.routeWebSocket('**/ws',socket=>{
    const server=socket.connectToServer();
    socket.onMessage(message=>{
      const value=JSON.parse(message);
      if(value.op==='task'&&value.action.action==='cancel')cancellations.push(value.request);
      server.send(message);
    });
    server.onMessage(message=>{
      const value=JSON.parse(message);
      if(hold&&value.type==='task_reply'&&cancellations.includes(value.request)) {
        held.push(()=>socket.send(message));return;
      }
      socket.send(message);
    });
  });
  const fixture=await startFixture({async respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&
      ['TREE_STOP_CHILD','Continue the stopped child'].includes(text(m)));
    if(child) {
      res.writeHead(200,{'content-type':'text/event-stream'});
      res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:{content:'Stop recovery child'},finish_reason:null}]})}\n\n`);
      await new Promise(resolve=>{gates.add(resolve);res.once('close',resolve);});
      res.end('data: [DONE]\n\n');
    } else finish(res,turn.messages.some(m=>m.role==='tool')
      ?{content:'Stop recovery parent'}
      :call('task',{description:'Stop recovery',prompt:'TREE_STOP_CHILD',subagent_type:'explore'},'stop-child'));
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Stop recovery root');await prompt.press('Enter');
    await expect(page.getByText('Stop recovery parent',{exact:true})).toBeVisible();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#transcript')).toContainText('Stop recovery child');
    const stop=page.getByRole('button',{name:'Stop task',exact:true});
    await expect(stop).toBeEnabled();
    await stop.click();
    await expect.poll(()=>held.length).toBe(1);
    await expect(page.locator('#status')).toContainText('cancelled');
    await prompt.fill('Continue the stopped child');await prompt.press('Enter');
    await expect(page.locator('#status')).toContainText('running');
    await page.clock.fastForward(10001);
    expect(cancellations).toHaveLength(1);
    await expect(stop).toBeEnabled();
    await stop.click();
    await expect.poll(()=>held.length).toBe(2);
    await expect(page.locator('#status')).toContainText('cancelled');
    held.shift()();
    await prompt.fill('Continue the stopped child');await prompt.press('Enter');
    await expect(page.locator('#status')).toContainText('running');
    await expect(stop).toBeDisabled();
    held.shift()();
    await expect(stop).toBeEnabled();
    hold=false;
    await stop.click();
    await expect(page.locator('#status')).toContainText('cancelled');
    expect(cancellations).toHaveLength(3);
  } finally {for(const release of gates)release();await fixture.close();}
});

test('following child output stays windowed and Load earlier first reveals cached blocks',async({page})=>{
  let release;
  const gate=new Promise(resolve=>{release=resolve;});
  let prepends=0,merges=0;
  await page.routeWebSocket('**/ws',socket=>{
    const server=socket.connectToServer();
    server.onMessage(message=>{
      const value=JSON.parse(message);
      if(value.type==='transcript_prepend')prepends++;
      if(value.type==='transcript_merge')merges++;
      socket.send(message);
    });
  });
  const fixture=await startFixture({async respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&text(m).startsWith('TREE_WINDOW_CHILD'));
    const count=turn.messages.filter(m=>m.role==='tool').length;
    if(!child) {finish(res,count?{content:'Window parent'}:call('task',{description:'Window child',prompt:'TREE_WINDOW_CHILD',subagent_type:'explore'},'window-child'));return;}
    res.writeHead(200,{'content-type':'text/event-stream'});
    const send=(delta,reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`);
    if(count===0) {send({content:'Window child ready'});await gate;}
    const delta=count<85?{content:`Window round ${count}`, ...call('read_file',{file_path:'example.txt',offset:count+1,limit:1},`read-${count}`)}:{content:'Window child done'};
    send(delta);send({},delta.tool_calls?'tool_calls':'stop');res.end('data: [DONE]\n\n');
  }});
  try {
    await writeFile(join(fixture.root,'example.txt'),Array.from({length:100},(_,i)=>`Window line ${i}`).join('\n'));
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Window root');await prompt.press('Enter');
    await expect(page.getByText('Window parent',{exact:true})).toBeVisible();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#transcript')).toContainText('Window child ready');
    release();
    await expect(page.locator('#transcript')).toContainText('Window child done');
    await expect(page.locator('#status')).toContainText('idle');
    expect(await page.locator('#transcript .block.assistant, #transcript .tool-row').count()).toBeLessThanOrEqual(150);
    const calls=fixture.requests.length;
    await page.locator('#transcript').evaluate(n=>{n.scrollTop=0;});
    await expect.poll(()=>prepends).toBeGreaterThan(0);
    await page.getByRole('button',{name:'Load earlier messages',exact:true}).click();
    await expect(page.locator('#transcript')).toContainText('Window round 0');
    expect(merges).toBe(0);
    expect(fixture.requests).toHaveLength(calls);
  } finally {release();await fixture.close();}
});

test('deleting a root removes its open child views and drains their real processes',async({page})=>{
  const fixture=await startFixture({respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&text(m)==='TREE_DELETE_CHILD');
    const ran=turn.messages.some(m=>m.role==='tool');
    finish(res,child
      ? call('bash',{command:'echo $$ > delete-child.pid; sleep 60'},'delete-bash')
      : ran?{content:'Delete parent ready'}:call('task',{description:'Delete child',prompt:'TREE_DELETE_CHILD',subagent_type:'general'},'delete-child'));
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Delete tree root');await prompt.press('Enter');
    await expect.poll(()=>readFile(join(fixture.root,'delete-child.pid'),'utf8').catch(()=>'')).toMatch(/^\d+\n$/);
    const pid=Number(await readFile(join(fixture.root,'delete-child.pid'),'utf8'));
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#status')).toContainText('running');
    await page.getByRole('button',{name:'Return to parent',exact:true}).click();
    await page.locator('.session-row.active [data-session-menu]').click();
    await page.locator('#session-menu').getByRole('menuitem',{name:'Delete',exact:true}).click();
    await confirmDelete(page);
    await expect(page.locator('[data-open-child]')).toHaveCount(0);
    await expect(page.locator('#transcript')).toContainText('connected');
    await expect.poll(()=>{try{process.kill(pid,0);return false;}catch(e){return e.code==='ESRCH';}}).toBe(true);
    const db=new DatabaseSync(join(fixture.home,'test.db'));
    db.exec('PRAGMA busy_timeout = 10000');
    expect(db.prepare('SELECT COUNT(*) AS count FROM subagent_sessions').get().count).toBe(0);
    db.close();
  } finally {await fixture.close();}
});

test('three waiting children accept same-child follow-up and Stop leaves both siblings running',async({page})=>{
  const fixture=await startFixture({respond(turn,res){
    const child=turn.messages.find(m=>m.role==='user'&&/^SLOT_CHILD:\d/.test(text(m)));
    const ran=turn.messages.some(m=>m.role==='tool');
    if(child) {
      const slot=/SLOT_CHILD:(\d)/.exec(text(child))[1];
      finish(res,ran?{content:'Slot waiting.'}:call('bash',{command:`echo $$ > slot-${slot}.pid; sleep 60`,run_in_background:true},`slot-bash-${slot}`));
    } else if(ran) finish(res,{content:'Three slots delegated.'});
    else finish(res,{tool_calls:[1,2,3].map((slot,index)=>({index,id:`delegate-${slot}`,type:'function',function:{name:'task',arguments:JSON.stringify({
      description:`Slot ${slot}`,prompt:`SLOT_CHILD:${slot}`,subagent_type:'general',
    })}}))});
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Fill three child slots');await prompt.press('Enter');
    for(const slot of [1,2,3]) await expect.poll(()=>readFile(join(fixture.root,`slot-${slot}.pid`),'utf8').catch(()=>'')).toMatch(/^\d+\n$/);
    await expect(page.getByText('Three slots delegated.',{exact:true}).last()).toBeVisible();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('[data-open-child]')).toHaveCount(3);
    await expect(page.locator('.children-toggle')).toHaveCount(1);
    await expect(page.locator('[data-open-child]').first()).toBeHidden();
    await page.locator('.children-toggle').click();
    await expect(page.locator('[data-open-child]').first()).toBeVisible();
    await expect(page.locator('#status')).toContainText('waiting');
    const slot=/SLOT_CHILD:(\d)/.exec(await page.locator('#transcript').innerText())[1];
    await prompt.fill('FOLLOW_AT_CAPACITY');await prompt.press('Enter');
    await expect(prompt).toHaveValue('');
    await expect.poll(()=>fixture.requests.some(turn=>turn.messages.some(m=>m.role==='user'&&text(m)==='FOLLOW_AT_CAPACITY'))).toBe(true);
    await page.getByRole('button',{name:'Stop task',exact:true}).click();
    await expect(page.locator('#status')).toContainText('cancelled');
    for(const sibling of [1,2,3].filter(n=>String(n)!==slot)) {
      const pid=Number(await readFile(join(fixture.root,`slot-${sibling}.pid`),'utf8'));
      expect(()=>process.kill(pid,0)).not.toThrow();
    }
  } finally {await fixture.close();}
});

test('the composer stays inert until the initial session snapshot arrives',async({page})=>{
  let releaseSnapshot,snapshotArrived;
  const held=new Promise(resolve=>{snapshotArrived=resolve;});
  await page.routeWebSocket('**/ws',socket=>{
    const server=socket.connectToServer();
    server.onMessage(message=>{
      if(JSON.parse(message).type==='snapshot') {
        releaseSnapshot=()=>socket.send(message);snapshotArrived();return;
      }
      socket.send(message);
    });
  });
  const fixture=await startFixture({respond(_turn,res){finish(res,{content:'Early draft accepted'});}});
  try {
    await page.goto(fixture.url);
    await held;
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(prompt).toBeDisabled();
    expect(fixture.requests).toHaveLength(0);
    releaseSnapshot();
    await expect(page.locator('#transcript')).toContainText('connected');
    await expect(prompt).toBeEnabled();
    await prompt.fill('Draft typed after the initial snapshot');
    await prompt.press('Enter');
    await expect(page.getByText('Early draft accepted',{exact:true})).toBeVisible();
    expect(fixture.requests).toHaveLength(1);
  } finally {await fixture.close();}
});
