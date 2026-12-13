import {expect,test} from '@playwright/test';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

test('a bounded review loop shows rounds, the revise edge and results without model calls',async({page})=>{
  const fixture=await startFixture();
  try{
    await writeFile(join(fixture.root,'research.py'),"import json,sys\njson.load(sys.stdin)\nprint(json.dumps({'notes':'fixed'}))\n");
    await writeFile(join(fixture.root,'report.py'),"import json,sys\nfrom pathlib import Path\nx=json.load(sys.stdin)\nloop=x['inputs']['_loop']\nif loop['round']>1:\n assert loop['previous_review']['feedback']=='Add evidence'\n assert Path(loop['previous_candidate']['path']).read_text()=='draft 1'\nPath('report.md').write_text('draft '+str(loop['round']))\nprint('{}')\n");
    await writeFile(join(fixture.root,'review.py'),"import json,sys\nfrom pathlib import Path\nx=json.load(sys.stdin)\nc=Path(x['inputs']['candidate']['path']).read_text()\nif c=='draft 1':\n r={'decision':'revise','feedback':'Add evidence','issues':[{'id':'e','blocking':True,'message':'Cite evidence'}]}\nelse:\n r={'decision':'accept','feedback':'Complete','issues':[]}\nprint(json.dumps({'review':r}))\n");
    await writeFile(join(fixture.root,'loop.yaml'),`schema_version: 1
name: loop-demo
entry: research
timeout_ms: 60000
max_steps: 64
nodes:
 - id: research
   uses: "@script"
   with: {interpreter: python3, script: research.py}
   outputs: {notes: {type: json, pointer: /notes}}
 - id: report
   uses: "@script"
   with: {interpreter: python3, script: report.py}
   inputs: {notes: {from: research.notes}}
   outputs: {candidate: {type: file, path: report.md}}
 - id: review
   uses: "@script"
   with: {interpreter: python3, script: review.py}
   inputs: {candidate: {from: report.candidate}}
   outputs: {decision: {type: json, pointer: /review}}
edges: [[research,report],[report,review]]
loops:
 - id: peer-review
   body: [report, review]
   max_rounds: 3
   candidate: {from: report.candidate}
   review: {from: review.decision}
`);
    await fixture.openWorkspace(page);
    const message=page.getByRole('textbox',{name:'Message',exact:true});
    await message.fill('call workflow {"action":"apply","workflow_id":"loopdemo","source_path":"loop.yaml","expected_revision":0}');
    await page.getByRole('button',{name:/^Send/}).click();
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await expect(studio.getByRole('button',{name:'Run workflow',exact:true})).toBeEnabled();
    await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    await expect(studio.getByRole('status')).toContainText('succeeded',{timeout:30000});
    await expect(studio.locator('#progress')).toContainText('peer-review: accepted 2/3');
    const chrome=await studio.locator('body').evaluate(()=>{
      const header=document.querySelector('header').getBoundingClientRect().height;
      const summary=document.querySelector('.run-summary').getBoundingClientRect().height;
      const nav=document.getElementById('pane-tabs').getBoundingClientRect().height;
      return {header,summary,nav,canvas:document.getElementById('viewport').getBoundingClientRect().height};
    });
    expect(chrome.header+chrome.summary+chrome.nav).toBeLessThanOrEqual(104);
    expect(chrome.canvas).toBeGreaterThan(300);
    await studio.locator('[data-node-id="report"]').click();
    await expect(studio.locator('[data-node-id="report"] small').nth(1)).toContainText('round 2');
    await studio.getByRole('button',{name:'Results',exact:true}).click();
    await expect(studio.locator('#results-review')).toContainText('Latest review (accept)');
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    const revise=studio.locator('#edges path[data-from="review"][data-to="report"]');
    await expect(revise).toHaveCount(1);
  }catch(error){console.log(fixture.log());throw error;}finally{await fixture.close();}
});
