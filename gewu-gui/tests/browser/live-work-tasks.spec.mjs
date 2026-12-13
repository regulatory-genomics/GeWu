import {expect,test} from '@playwright/test';
import {readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

const text=m=>typeof m.content==='string'?m.content:(m.content??[]).map(p=>p.text??'').join('');
const call=(name,args,id)=>({tool_calls:[{index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}}]});

test('async child accepts a busy follow-up, owns background Bash, and reports its later verification',async({page},testInfo)=>{
  const pageErrors=[];
  page.on('pageerror',error=>pageErrors.push(error.message));
  let releaseChild;
  const childGate=new Promise(resolve=>{releaseChild=resolve;});
  const fixture=await startFixture({async respond(turn,res){
    res.writeHead(200,{'content-type':'text/event-stream'});
    const send=(delta,reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`);
    const child=turn.messages.some(m=>m.role==='user'&&text(m).startsWith('CHILD:'));
    let delta;
    if(child) {
      const tools=turn.messages.filter(m=>m.role==='tool');
      if(!tools.length) {
        send({content:'Child preparing.'});
        await childGate;
        delta=call('bash',{command:'echo start >> child.starts; while [ ! -f release ]; do sleep 0.02; done; printf verified > result.txt; printf verified',run_in_background:true},'owned-bash');
      } else if(turn.messages.some(m=>m.role==='user'&&text(m).startsWith('Background bash '))) {
        delta=tools.some(m=>m.name==='read_file'||m.tool_call_id==='verify-file')
          ? {content:'Verified result from disk.'}
          : call('read_file',{file_path:'result.txt'},'verify-file');
      } else delta={content:'Tests started; background work remains.'};
    } else if(turn.messages.some(m=>m.role==='user'&&text(m).includes('Verified result from disk.'))) {
      delta={content:'Verified delegated result.'};
    } else if(turn.messages.some(m=>m.role==='tool')) delta={content:'Parent free while child works.'};
    else delta=call('task',{description:'Async verification',prompt:'CHILD: create and verify result.txt with managed Bash.',subagent_type:'general'},'delegate');
    send(delta);send({},delta.tool_calls?'tool_calls':'stop');res.end('data: [DONE]\n\n');
  }});
  try {
    await page.setViewportSize({width:1440,height:900});
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await prompt.fill('ASYNC: delegate verification and continue automatically');
    await prompt.press('Enter');
    await expect(page.getByText('Parent free while child works.',{exact:true})).toBeVisible();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    const childView=page.locator('#transcript');
    await expect(childView).toContainText('Child preparing.');
    const before=fixture.requests.length;
    await prompt.fill('ALSO: verify the result file before reporting success.');
    await prompt.press('Enter');
    await expect(prompt).toHaveValue('');
    expect(fixture.requests).toHaveLength(before);
    releaseChild();
    await expect.poll(()=>readFile(join(fixture.root,'child.starts'),'utf8').catch(()=>'' )).toBe('start\n');
    await expect(page.locator('#status')).toContainText('waiting');
    const draft='Keep these unsent follow-up instructions across live refresh.';
    await prompt.fill(draft);
    await writeFile(join(fixture.root,'release'),'go');
    await expect(childView).toContainText('Verified result from disk.');
    await expect(page.locator('#status')).toContainText('idle');
    await expect(prompt).toHaveValue(draft);
    await expect(prompt).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('dialog')).toHaveCount(0);
    await expect(page.getByText('Verified delegated result.',{exact:true})).toBeVisible();
    expect(await readFile(join(fixture.root,'result.txt'),'utf8')).toBe('verified');
    expect(await readFile(join(fixture.root,'child.starts'),'utf8')).toBe('start\n');
    expect(fixture.requests.some(turn=>turn.messages.some(m=>m.role==='user'&&text(m).startsWith('ALSO:')))).toBe(true);
    await expect(page.locator('.activity').filter({hasText:'Task reported'})).not.toHaveCount(0);
    const calls=fixture.requests.length;
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(childView).toContainText('Verified result from disk.');
    expect(fixture.requests).toHaveLength(calls);
    await page.screenshot({path:testInfo.outputPath('live-work-desktop.png')});
    await page.setViewportSize({width:390,height:844});
    await expect.poll(()=>page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
    await page.screenshot({path:testInfo.outputPath('live-work-mobile.png')});
    expect(pageErrors).toEqual([]);
  } catch(error) { throw Error(`${error}\n${fixture.log()}`); }
  finally {releaseChild();await fixture.close();}
});

test('Escape returns from the child view without interrupting the busy parent',async({page})=>{
  const pageErrors=[];
  page.on('pageerror',error=>pageErrors.push(error.message));
  const fixture=await startFixture({respond(turn,res){
    const child=turn.messages.some(m=>m.role==='user'&&text(m)==='ESC_CHILD');
    const ran=turn.messages.some(m=>m.role==='tool');
    const calls=[
      {index:0,id:'inspect',type:'function',function:{name:'task',arguments:JSON.stringify({description:'Inspection only',prompt:'ESC_CHILD',subagent_type:'explore'})}},
      {index:1,id:'parent-bash',type:'function',function:{name:'bash',arguments:JSON.stringify({command:'echo $$ > parent.pid; while [ ! -f parent-release ]; do sleep .02; done; printf parent-evidence'})}},
    ];
    const delta=child?{content:'Child inspection evidence'}:ran?{content:'Parent continued after inspection'}:{tool_calls:calls};
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [d,reason] of [[delta,null],[{},delta.tool_calls?'tool_calls':'stop']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    await page.getByRole('textbox',{name:'Message'}).fill('Keep working while I inspect');
    await page.getByRole('textbox',{name:'Message'}).press('Enter');
    await expect.poll(()=>readFile(join(fixture.root,'parent.pid'),'utf8').catch(()=>'' )).toMatch(/^\d+\n$/);
    await page.locator('.tool-summary').click();
    await page.getByRole('button',{name:'View subagent',exact:true}).first().click();
    await expect(page.locator('#transcript')).toContainText('Child inspection evidence');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(page.getByRole('button',{name:'Return to parent',exact:true})).toHaveCount(0);
    const pid=Number(await readFile(join(fixture.root,'parent.pid'),'utf8'));
    expect(()=>process.kill(pid,0)).not.toThrow();
    await writeFile(join(fixture.root,'parent-release'),'go');
    await expect(page.getByText('Parent continued after inspection',{exact:true}).last()).toBeVisible();
    expect(pageErrors).toEqual([]);
  } finally {await fixture.close();}
});
