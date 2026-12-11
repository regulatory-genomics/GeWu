import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';
import {once} from 'node:events';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';

test('Studio replaces the YAML button and saved runs remain inspectable after reconnect', async ({page})=>{
  const fixture=await startFixture({respond(_turn,res) {
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [delta,finish_reason] of [[{content:'accepted report'},null],[{},'stop']]) {
      res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',choices:[{index:0,delta,finish_reason}]})}\n\n`);
    }
    res.end('data: [DONE]\n\n');
  }});
  try {
    await writeFile(join(fixture.root,'workflow.yaml'),'schema_version: 1\nname: saved-report\nnodes:\n - id: write\n   uses: "@basic_agent"\n   with: {tools: [], prompt: Write a report}\n   outputs: {text: {type: text}}\n');
    await fixture.openWorkspace(page);
    await expect(page.getByRole('button',{name:'Workflows',exact:true})).toHaveCount(0);
    // Use the standard fixture provider for authoring, then the configured node response.
    const config=await (await page.request.get(`${fixture.url}/api/config`)).json();
    const cli=async(...args)=>{const child=fixture.start(['workflow','--server',config.server,...args]);let output='';child.stdout.on('data',v=>output+=v);const[code]=await once(child,'exit');expect(code).toBe(0);return JSON.parse(output);};
    await cli('apply','workflow.yaml','--workflow-id','report','--expected-revision','0');
    await page.getByRole('button',{name:'Show files',exact:true}).click();
    await page.getByRole('tab',{name:'PREVIEW',exact:true}).click();
    await page.locator('.plugin-row').filter({hasText:'Workflow Studio'}).getByRole('button',{name:'Open…',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await studio.getByRole('button',{name:'saved-report · r1',exact:true}).click();
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await expect(studio.locator('[data-node-id="write"]')).toBeVisible();
    expect(fixture.requests.length).toBe(0);
    await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    await expect(studio.getByRole('status')).toContainText('succeeded');
    await studio.locator('[data-node-id="write"]').click();
    await studio.getByRole('button',{name:'Read output text',exact:true}).click();
    await expect(studio.locator('#output')).toContainText('accepted report');
    await writeFile(join(fixture.root,'workflow.yaml'),'invalid: edited source');
    await page.reload();
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    await expect(studio.locator('[data-node-id="write"]')).toBeVisible();
    await expect(studio.getByRole('status')).toContainText('succeeded');
    await studio.locator('[data-node-id="write"]').click();
    await studio.getByRole('button',{name:'Read output text',exact:true}).click();
    await expect(studio.locator('#output')).toContainText('accepted report');
    expect(fixture.requests.length).toBe(1);
  } finally {await fixture.close();}
});

test('CLI and agent tool use the same frozen package and structured output reader', async ({page})=>{
  const fixture=await startFixture();
  try {
    await fixture.openWorkspace(page);
    const config=await (await page.request.get(`${fixture.url}/api/config`)).json();
    const cli=async (...args)=>{
      const child=fixture.start(['workflow','--server',config.server,...args]);
      let output='',error='';
      child.stdout.on('data',v=>output+=v);child.stderr.on('data',v=>error+=v);
      const [code]=await once(child,'exit');
      if(code!==0) throw Error(`${error}\n${output}`);
      return JSON.parse(output);
    };
    const source='schema_version: 1\nname: common-entry\nnodes:\n - id: score\n   uses: "@script"\n   with: {interpreter: python3, script: score.py}\n   outputs: {result: {type: json}}\n';
    await writeFile(join(fixture.root,'score.py'),"print('{\"passed\":false,\"score\":0}')");
    await writeFile(join(fixture.root,'workflow.yaml'),source);
    const checked=await cli('check',join(fixture.root,'workflow.yaml'));
    expect(checked.ok).toBe(true);
    expect((await cli('list')).data.runs).toHaveLength(0);
    await page.getByRole('textbox',{name:'Message',exact:true}).fill(`call workflow ${JSON.stringify({action:'submit',run_id:'via-agent',source,base_dir:'.'})}`);
    await page.getByRole('button',{name:/^Send/}).click();
    await expect.poll(async()=>{
      try{return (await cli('get','via-agent')).data.run.status;}catch{return 'pending';}
    }).toBe('succeeded');
    const run=await cli('get','via-agent');
    expect(run.data.run.package_digest).toBe(checked.data.package.digest);
    const output=await cli('output','via-agent','score','result','--limit','100');
    expect(JSON.parse(Buffer.from(output.data.content_base64,'base64').toString())).toEqual({passed:false,score:0});
    expect(output.data.origin.token).toBeTruthy();
  } finally {await fixture.close();}
});
