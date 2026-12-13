import {expect,test} from '@playwright/test';
import {cp,readFile,writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {createHash} from 'node:crypto';
import {execFile as executeFile} from 'node:child_process';
import {promisify} from 'node:util';
import {startFixture} from './fixtures.mjs';

const example=fileURLToPath(new URL('../../../examples/live-work/',import.meta.url));
const oldParser='    return [line.split(",") for line in path.read_text(encoding="utf-8").splitlines()]';
const newParser='    with path.open(newline="", encoding="utf-8") as handle:\n        return list(csv.reader(handle))';
const text=message=>typeof message.content==='string'?message.content:(message.content??[]).map(part=>part.text??'').join('');
const tool=(name,args,id='case-call')=>({index:0,id,type:'function',function:{name,arguments:JSON.stringify(args)}});

test('Live Work: repair, same-process handoff, review and automatic result verification from one prompt',async({page},testInfo)=>{
  let releaseReview;
  let reviewTimer;
  const reviewGate=new Promise(resolve=>{releaseReview=()=>{clearTimeout(reviewTimer);resolve();};});
  const fixture=await startFixture({async respond(turn,res){
    const reviewer=turn.messages.some(message=>message.role==='user'&&text(message).includes('CASE_REVIEW:'));
    const marker=turn.messages.findLastIndex(message=>message.role==='user'&&text(message).startsWith('CASE:'));
    const completion=turn.messages.findLastIndex(message=>message.role==='user'&&text(message).startsWith('Background bash '));
    const reviewReport=turn.messages.findLastIndex(message=>message.role==='user'&&text(message).startsWith('Background task '));
    const results=turn.messages.slice(marker+1).filter(message=>message.role==='tool');
    const send=(delta,reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`);
    res.writeHead(200,{'content-type':'text/event-stream'});
    let calls;
    if (reviewer) {
      const outputs=turn.messages.filter(message=>message.role==='tool');
      if (!outputs.length) calls=['report.py','test_report.py','baseline.log','report.acceptance.json'].map((file_path,index)=>({...tool('read_file',{file_path},`review-${index}`),index}));
      else {
        const evidence=outputs.map(text).join('\n');
        const verified=['csv.reader(handle)','html.escape','test_csv_quoting_and_multiline_cells','FAIL:','captured'].every(item=>evidence.includes(item));
        send({content:verified?'Reviewed actual parser, escaping and regression evidence. Acceptance is still gated.':'Review could not verify the evidence.'});
        // Explicit CI-only provider stream gate; file reads above are real.
        reviewTimer=setTimeout(releaseReview,10000);
        await reviewGate;
        send({},'stop');res.end('data: [DONE]\n\n');return;
      }
    } else if (completion>marker) {
      const completedResults=turn.messages.slice(completion+1).filter(message=>message.role==='tool');
      if (!completedResults.length) {
        const job_id=text(turn.messages[completion]).match(/^Background bash (\S+):/)[1];
        calls=[tool('bash_output',{job_id},'acceptance-output')];
      } else if (completedResults.length===1) calls=[tool('read_file',{file_path:'report.acceptance.json'},'manifest'),{...tool('read_file',{file_path:'report.html'},'report'),index:1}];
      else {
        const evidence=completedResults.map(text).join('\n');
        const verified=['"status":"succeeded"','ACCEPTED snapshot=','"passed"','&lt;script&gt;'].every(item=>evidence.includes(item));
        send({content:verified?'Verified the frozen acceptance result and the escaped HTML report.':'Could not verify the final artifacts.'});
      }
    } else if (reviewReport>marker) {
      send({content:text(turn.messages[reviewReport]).includes('Reviewed actual parser')
        ?'Review complete. Acceptance is still running; I will check it when notified.'
        :'Review did not verify the repair.'});
    } else {
      const steps=[
        ['read_file',{file_path:'report.py'}],
        ['bash',{command:'set -o pipefail; python3 acceptance.py --output baseline.html 2>&1 | tee baseline.log'}],
        ['edit_file',{file_path:'report.py',old_string:oldParser,new_string:newParser}],
        ['bash',{command:'set -o pipefail; echo $$ > acceptance.pid; printf "start\\n" >> acceptance.starts; python3 acceptance.py --wait-for release --output report.html 2>&1 | tee acceptance.log'}],
        ['task',{description:'Independent CSV review',prompt:'CASE_REVIEW: Independently read report.py, test_report.py, baseline.log and report.acceptance.json. Check CSV parsing and HTML escaping. Do not edit. Do not claim the gated acceptance has passed.',subagent_type:'explore'}],
      ];
      if (results.length<steps.length) calls=[tool(...steps[results.length])];
      else send({content:'Review admitted. Acceptance and review are still running.'});
    }
    if(calls) send({tool_calls:calls});
    send({},calls?'tool_calls':'stop');res.end('data: [DONE]\n\n');
  }});
  try {
    await cp(example,fixture.root,{recursive:true});
    await fixture.restoreWorkspace(page);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('CASE: repair the CSV report and run Live Work acceptance');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');
    await expect.poll(()=>readFile(join(fixture.root,'acceptance.log'),'utf8').catch(()=>'' ),{timeout:15000}).toContain('DEMO_GATE_READY');
    expect(await readFile(join(fixture.root,'baseline.log'),'utf8')).toContain('FAIL: test_csv_quoting_and_multiline_cells');
    const baseline=JSON.parse(await readFile(join(fixture.root,'baseline.acceptance.json'),'utf8'));
    expect(baseline.status).toBe('failed');
    const captured=JSON.parse(await readFile(join(fixture.root,'report.acceptance.json'),'utf8'));
    expect(captured.status).toBe('captured');
    expect(captured.snapshot_sha256).not.toBe(baseline.snapshot_sha256);
    const digest=createHash('sha256');
    for(const name of ['report.py','test_report.py','input.csv']) {
      const bytes=await readFile(join(fixture.root,name));
      digest.update(`${name}\0${bytes.length}\0`);digest.update(bytes);
      expect(captured.inputs[name]).toBe(createHash('sha256').update(bytes).digest('hex'));
    }
    expect(captured.snapshot_sha256).toBe(digest.digest('hex'));
    expect(await readFile(join(fixture.root,'test_report.py'),'utf8')).toBe(await readFile(join(example,'test_report.py'),'utf8'));
    const pid=Number(await readFile(join(fixture.root,'acceptance.pid'),'utf8'));
    await page.locator('.tool-summary').click();
    await page.getByRole('button',{name:'Move to background',exact:true}).click();
    expect(()=>process.kill(pid,0)).not.toThrow();
    expect(await readFile(join(fixture.root,'acceptance.starts'),'utf8')).toBe('start\n');
    await page.getByRole('button',{name:'View subagent',exact:true}).click();
    const review=page.locator('#transcript');
    await expect(review).toContainText('Reviewed actual parser');
    await expect(review).toBeInViewport();
    await page.screenshot({path:testInfo.outputPath('review.png')});
    await page.keyboard.press('Escape');releaseReview();
    await expect(page.getByText('Review complete. Acceptance is still running; I will check it when notified.',{exact:true})).toBeVisible();
    const calls=fixture.requests.length;
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    const originalInput=await readFile(join(fixture.root,'input.csv'));
    // A later edit must not be certified by acceptance of the captured input.
    await writeFile(join(fixture.root,'input.csv'),'changed,after,capture\nnot,the,input\n');
    await writeFile(join(fixture.root,'release'),'go');
    await page.locator('[data-bash-completion]').filter({hasText:'succeeded'}).click();
    const output=page.getByRole('dialog',{name:'Bash job'});
    await expect(output.locator('pre')).toContainText('Ran 4 tests');
    await expect(output.locator('pre')).toContainText('ACCEPTED snapshot=');
    await expect(page.getByText('Verified the frozen acceptance result and the escaped HTML report.',{exact:true})).toHaveCount(1);
    expect(fixture.requests).toHaveLength(calls+3);
    const manifest=JSON.parse(await readFile(join(fixture.root,'report.acceptance.json'),'utf8'));
    expect(manifest.status).toBe('passed');
    expect(manifest.snapshot_sha256).toBe(captured.snapshot_sha256);
    expect(manifest.inputs['input.csv']).not.toBe(createHash('sha256').update(await readFile(join(fixture.root,'input.csv'))).digest('hex'));
    await writeFile(join(fixture.root,'input.csv'),originalInput);
    expect(manifest.output.sha256).toBe(createHash('sha256').update(await readFile(join(fixture.root,'report.html'))).digest('hex'));
    const savedRecord=await readFile(join(fixture.root,'report.acceptance.json'),'utf8');
    const rejected=await promisify(executeFile)('python3',['acceptance.py','--output','report.html'],{cwd:fixture.root}).catch(error=>error);
    expect(rejected.code).toBe(2);expect(rejected.stderr).toContain('choose a fresh .html output');
    expect(await readFile(join(fixture.root,'report.acceptance.json'),'utf8')).toBe(savedRecord);
    await output.getByRole('button',{name:'Close',exact:true}).click();
    const reveal=page.getByRole('button',{name:'Show files'});if(await reveal.isVisible())await reveal.click();
    await page.getByRole('button',{name:'Refresh files'}).click();
    await page.locator('[data-path="report.html"]').click({button:'right'});
    const [preview]=await Promise.all([page.waitForEvent('popup'),page.getByRole('menuitem',{name:'Preview',exact:true}).click()]);
    await expect(preview.getByRole('heading')).toHaveText('CSV acceptance report');
    await expect(preview.getByRole('cell')).toHaveCount(6);
    await expect(preview.getByRole('cell',{name:'Han, Gilbert',exact:true})).toBeVisible();
    await expect(preview.getByRole('cell',{name:'微胶质细胞',exact:true})).toBeVisible();
    await expect(preview.locator('script')).toHaveCount(0);
    await preview.screenshot({path:testInfo.outputPath('report.png')});await preview.close();
    expect(fixture.requests).toHaveLength(calls+3);
    const followup=fixture.requests[calls];
    expect(followup.messages.map(text).join('\n')).toContain('Background bash');
    expect(followup.messages.map(text).join('\n')).toContain('bash_output(job_id=');
    expect(fixture.requests.at(-1).messages.filter(message=>message.role==='user'&&text(message).startsWith('CASE:'))).toHaveLength(1);
  } catch(error) {throw new Error(`${error}\n${fixture.log()}`);}
  finally {releaseReview();await fixture.close();}
});
