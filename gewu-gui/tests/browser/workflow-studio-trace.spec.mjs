import {expect,test} from '@playwright/test';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

test('readable frozen node settings, parallel progress and live tool errors survive view changes',async({page},testInfo)=>{
  let release;const gate=new Promise(resolve=>release=resolve);
  const fixture=await startFixture({async respond(turn,res){
    const control=turn.tools?.some(t=>t.function.name==='workflow');
    const user=turn.messages.findLast(m=>m.role==='user');
    const content=typeof user?.content==='string'?user.content:(user?.content??[]).map(p=>p.text??'').join('\n');
    const hasResult=turn.messages.some(m=>m.role==='tool');
    const command=/^call workflow (\{[^\n]*\})$/m.exec(content);
    const send=(delta,finish_reason)=>res.write(`data: ${JSON.stringify({id:'trace-fixture',model:'fixture',choices:[{index:0,delta,finish_reason}]})}\n\n`);
    res.writeHead(200,{'content-type':'text/event-stream'});
    if(control&&command&&!hasResult)send({role:'assistant',tool_calls:[{index:0,id:'control',type:'function',function:{name:'workflow',arguments:command[1]}}]},'tool_calls');
    else if(!control&&turn.tools?.some(t=>t.function.name==='read_file')&&!hasResult)send({role:'assistant',tool_calls:[{index:0,id:'read',type:'function',function:{name:'read_file',arguments:JSON.stringify({file_path:'/outside-attempt'})}}]},'tool_calls');
    else {if(!control)await gate;send({role:'assistant',content:control?'Saved.':'Public research evidence, not private reasoning.'},'stop');}
    res.end('data: [DONE]\n\n');
  }});
  try{
    await writeFile(join(fixture.root,'start.py'),"import json,sys\njson.load(sys.stdin)\nprint('{\"topic\":\"ATAC-seq\"}')\n");
    const prompt='Investigate the actual evidence. '+ 'Long prompt detail. '.repeat(400);
    await writeFile(join(fixture.root,'team.yaml'),`schema_version: 1
name: Observable team
entry: brief
nodes:
 - id: brief
   uses: '@script'
   with: {interpreter: python3, script: start.py}
   outputs: {topic: {type: json, pointer: /topic}}
 - id: analyst_web
   uses: '@basic_agent'
   with: {base: explore, model: local/fixture, tools: [read_file], prompt: '${prompt}'}
   inputs: {topic: {from: brief.topic}}
   outputs: {answer: {type: text}}
 - id: analyst_repo
   uses: '@basic_agent'
   with: {base: explore, model: local/fixture, tools: [read_file], prompt: 'Inspect repository evidence.'}
   outputs: {answer: {type: text}}
 - id: reporter
   uses: '@basic_agent'
   with: {model: local/fixture, tools: [], prompt: 'Summarize both analysts.'}
   inputs: {web: {from: analyst_web.answer}, repo: {from: analyst_repo.answer}}
   outputs: {answer: {type: text}}
edges: [[brief,analyst_web],[brief,analyst_repo],[analyst_web,reporter],[analyst_repo,reporter]]
`);
    await fixture.openWorkspace(page);
    const message=page.getByRole('textbox',{name:'Message',exact:true});
    await message.fill('call workflow {"action":"apply","workflow_id":"observable","source_path":"team.yaml","expected_revision":0}');await page.getByRole('button',{name:/^Send/}).click();
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await studio.locator('[data-node-id="analyst_web"]').click();
    await expect(studio.locator('#node-details')).toContainText('Tools');
    await expect(studio.locator('#node-details')).toContainText('None configured');
    await expect(studio.locator('#node-details')).toContainText('read_file');
    await studio.getByRole('button',{name:'Prompt',exact:true}).click();
    await studio.getByRole('button',{name:'Role prompt',exact:true}).click();
    await expect(studio.locator('#prompt-text')).toHaveText(prompt);
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    for(const id of ['analyst_web','analyst_repo'])await expect(studio.locator(`[data-node-id="${id}"]`)).toHaveAttribute('data-status','running');
    await expect(studio.locator('#progress')).toContainText('1/4');
    await studio.getByRole('button',{name:'Activity',exact:true}).click();
    await expect(studio.locator('#trace-list')).toContainText('read_file');
    await expect(studio.locator('#trace-list')).toContainText('outside of working directory');
    await expect(studio.locator('#trace-state')).toContainText('Live');
    await studio.getByRole('button',{name:'Pause updates',exact:true}).click();
    await expect(studio.locator('#trace-state')).toContainText('Paused');
    await studio.getByRole('button',{name:'Resume updates',exact:true}).click();
    release();
    await expect(studio.locator('#status')).toContainText('succeeded');
    await expect(studio.locator('#trace-state')).toContainText('Complete');
    await expect(studio.locator('#trace-list')).toContainText('Public research evidence');
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    await studio.locator('[data-node-id="analyst_web"]').click();
    await studio.getByRole('button',{name:'Node',exact:true}).click();
    await studio.getByRole('button',{name:'Overview',exact:true}).click();
    await expect(studio.locator('#node-details')).toContainText('Frozen run');
    await studio.getByRole('button',{name:'Inputs',exact:true}).click();
    await expect(studio.locator('#node-details')).toContainText('brief.topic');
    await expect(studio.locator('#node-details')).toContainText('ATAC-seq');
    await studio.getByRole('button',{name:'Prompt',exact:true}).click();
    await studio.getByRole('button',{name:'Submitted prompt',exact:true}).click();
    await expect(studio.locator('#prompt-text')).toContainText('Workflow inputs');
    await expect(studio.locator('#prompt-text')).toContainText('ATAC-seq');
    await studio.getByRole('button',{name:'Overview',exact:true}).click();
    await page.setViewportSize({width:1680,height:1100});
    await page.getByRole('button',{name:'Expand editor',exact:true}).click();
    await page.getByRole('combobox',{name:'Conversation position',exact:true}).selectOption('hidden');
    await expect(page.getByRole('textbox',{name:'Message',exact:true})).toBeHidden();
    // Width is the iframe's available space, not the outer desktop viewport.
    for(const width of [400,700,1000,1400]){
      await page.locator('iframe[title="Workflow Studio"]').evaluate((frame,width)=>{frame.style.width=`${width}px`;frame.style.maxWidth='none';},width);
      await studio.getByRole('button',{name:'Canvas',exact:true}).click();
      expect(await studio.locator('body').evaluate(()=>document.documentElement.scrollWidth<=innerWidth+1)).toBe(true);
      await expect(studio.locator('[data-node-id="analyst_web"]')).toBeInViewport({ratio:.9});
      expect(await studio.locator('[data-node-id="analyst_web"] strong').evaluate(label=>parseFloat(getComputedStyle(label).fontSize)*Number(/scale\(([^)]+)\)/.exec(document.getElementById('stage').style.transform)[1]))).toBeGreaterThanOrEqual(11);
      if(width===1400){await expect(studio.getByRole('heading',{name:'Tools',exact:true})).toBeInViewport();await expect(studio.getByRole('heading',{name:'Skills',exact:true})).toBeInViewport();}
      await page.locator('iframe[title="Workflow Studio"]').screenshot({path:testInfo.outputPath(`studio-${width}.png`)});
    }
  }finally{release();await fixture.close();}
});

test('activity pages stay bounded, retain history and fence rapid node filters',async({page})=>{
  test.setTimeout(90000);
  const fixture=await startFixture({respond(turn,res){
    const control=turn.tools?.some(t=>t.function.name==='workflow');
    const content=JSON.stringify(turn.messages.findLast(m=>m.role==='user')?.content);
    const send=(delta,finish_reason)=>res.write(`data: ${JSON.stringify({id:'many-events',model:'fixture',choices:[{index:0,delta,finish_reason}]})}\n\n`);
    res.writeHead(200,{'content-type':'text/event-stream'});
    if(control&&!turn.messages.some(m=>m.role==='tool')){
      const call=JSON.parse(turn.messages.findLast(m=>m.role==='user').content[0].text.replace('call workflow ',''));
      send({role:'assistant',tool_calls:[{index:0,id:'control',type:'function',function:{name:'workflow',arguments:JSON.stringify(call)}}]},'tool_calls');
    }else send({role:'assistant',content:control?'Saved.':`${content.includes('worker_a')?'worker_a':'other worker'} ${'public evidence '.repeat(40000)}`},'stop');
    res.end('data: [DONE]\n\n');
  }});
  try{
    await writeFile(join(fixture.root,'a.py'),"print('{}')\n");
    const workers=['worker_a','worker_b','worker_c','worker_d'];
    const nodes=workers.map(id=>` - id: ${id}\n   uses: '@basic_agent'\n   with: {model: local/fixture, tools: [], prompt: '${id} public activity.'}\n   outputs: {text: {type: text}}\n`).join('');
    await writeFile(join(fixture.root,'many.yaml'),`schema_version: 1\nname: Many events\nentry: start\nnodes:\n - id: start\n   uses: '@script'\n   with: {interpreter: python3, script: a.py}\n${nodes}edges: [${workers.map(w=>`[start,${w}]`).join(',')}]\n`);
    await fixture.openWorkspace(page);
    await page.getByRole('textbox',{name:'Message',exact:true}).fill('call workflow {"action":"apply","workflow_id":"many","source_path":"many.yaml","expected_revision":0}');
    await page.getByRole('button',{name:/^Send/}).click();
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    await expect(studio.locator('#identity')).toContainText('wf-');
    await studio.getByRole('button',{name:'Activity',exact:true}).click();
    await expect(studio.locator('#trace-state')).toHaveText('Complete',{timeout:60000});
    expect(await studio.locator('.trace-row').count()).toBeLessThanOrEqual(500);
    await expect(studio.getByRole('button',{name:'Load earlier activity',exact:true})).toBeVisible();
    await studio.getByRole('button',{name:'Load earlier activity',exact:true}).click();
    await expect(studio.locator('#trace-state')).toHaveText('History');
    await studio.getByRole('button',{name:'Back to latest',exact:true}).click();
    await studio.getByLabel('Activity node').selectOption({label:'worker_b'});
    await studio.getByLabel('Activity node').selectOption({label:'worker_a'});
    await expect(studio.locator('#trace-state')).toHaveText('Complete',{timeout:15000});
    await expect(studio.locator('#trace-list')).not.toContainText('worker_b · attempt');
    await expect(studio.locator('#trace-list')).toContainText('worker_a · attempt');
  }finally{await fixture.close();}
});
