import {expect,test} from '@playwright/test';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

function team(prompt='Research the topic independently') {
  return `schema_version: 1
name: Research team
nodes:
  - id: start
    uses: "@script"
    with: {interpreter: python3, script: start.py}
  - id: left
    uses: "@basic_agent"
    with: {prompt: "${prompt}", tools: []}
    outputs: {text: {type: text}}
  - id: right
    uses: "@basic_agent"
    with: {prompt: "Research another perspective", tools: []}
    outputs: {text: {type: text}}
  - id: summarize
    uses: "@basic_agent"
    with: {prompt: "Summarize both perspectives", tools: []}
    inputs: {left: {from: left.text}, right: {from: right.text}}
    outputs: {text: {type: text}}
  - id: review
    uses: "@basic_agent"
    with: {prompt: "Review the summary", tools: []}
    inputs: {summary: {from: summarize.text}}
    outputs: {text: {type: text}}
    validation: {interpreter: python3, script: validate.py}
entry: start
edges: [[start,left],[start,right],[left,summarize],[right,summarize],[summarize,review]]
`;
}

test('an agent writes complete resources, shows the exact revision, edits selection and runs accepted outputs',async({page})=>{
  let selectedContext=false;
  const fixture=await startFixture({respond(turn,res){
    const controller=turn.tools?.some(t=>t.function.name==='workflow');
    const messages=turn.messages;
    const userIndex=messages.map(m=>m.role).lastIndexOf('user');
    const user=JSON.stringify(messages[userIndex]?.content);
    const edit=user.includes('Change selected');
    if(edit)selectedContext ||= JSON.stringify(messages).includes('workflow_target')&&JSON.stringify(messages).includes('left');
    const steps=edit?[
      ['write_file',{file_path:'workflows/team/workflow.yaml',content:team('Check facts with independent evidence')}],
      ['workflow',{action:'apply',workflow_id:'team',source_path:'workflows/team/workflow.yaml',expected_revision:1}],
      ['workflow',{action:'show',target:{kind:'definition',workflow_id:'team',revision:2},node_id:'left'}],
    ]:[
      ['write_file',{file_path:'workflows/team/workflow.yaml',content:team()}],
      ['write_file',{file_path:'workflows/team/validate.py',content:"import json,sys\njson.load(sys.stdin)\nprint(json.dumps({'valid':True,'violations':[]}))\n"}],
      ['write_file',{file_path:'workflows/team/start.py',content:"import json,sys\njson.load(sys.stdin)\nprint('{}')\n"}],
      ['workflow',{action:'apply',workflow_id:'team',source_path:'workflows/team/workflow.yaml',expected_revision:0}],
      ['workflow',{action:'show',target:{kind:'definition',workflow_id:'team',revision:1}}],
    ];
    const step=messages.slice(userIndex+1).filter(m=>m.role==='tool').length;
    const send=(delta,finish_reason)=>res.write(`data: ${JSON.stringify({id:'studio-fixture',model:'fixture',choices:[{index:0,delta,finish_reason}]})}\n\n`);
    res.writeHead(200,{'content-type':'text/event-stream'});
    if(controller&&step<steps.length){const[name,args]=steps[step];send({role:'assistant',tool_calls:[{index:0,id:`call-${step}`,type:'function',function:{name,arguments:JSON.stringify(args)}}]},'tool_calls');}
    else send({role:'assistant',content:controller?'Team ready.':'Accepted research evidence.'},'stop');
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.openWorkspace(page);
    const message=page.getByRole('textbox',{name:'Message',exact:true});
    await message.fill('Build demo team and show it');await page.getByRole('button',{name:/^Send/}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await expect(studio.locator('[data-node-id]')).toHaveCount(5);
    expect(await readFile(join(fixture.root,'workflows/team/validate.py'),'utf8')).toContain('violations');
    await studio.locator('[data-node-id="left"]').click();
    await expect(studio.locator('#node-details')).toContainText('Research the topic');
    await message.fill('Change selected node to fact checking and show it');await page.getByRole('button',{name:/^Send/}).click();
    await expect(studio.locator('#identity')).toContainText('revision 2');
    await expect(studio.locator('#node-details')).toContainText('Check facts');
    expect(selectedContext).toBe(true);
    await studio.getByRole('button',{name:'Fit graph',exact:true}).click();
    await studio.getByRole('button',{name:'Team',exact:true}).click();
    await expect(studio.locator('#team article')).toHaveCount(4);
    await expect(studio.locator('[data-node-id="review"]')).toBeInViewport({ratio:.9});
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await expect(studio.getByRole('button',{name:'Run workflow',exact:true})).toBeEnabled();
    await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    await expect(studio.getByRole('status')).toContainText('succeeded');
    await studio.locator('[data-node-id="review"]').click();
    await expect(studio.locator('#node-details')).toContainText('Review the summary');
    await studio.getByRole('button',{name:'Read output text',exact:true}).click();
    await expect(studio.locator('#output')).toContainText('Accepted research evidence.');
  }catch(error){console.log(fixture.log());throw error;}finally{await fixture.close();}
});
