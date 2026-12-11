import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {readFile} from 'node:fs/promises';

const source=`schema_version: 1
name: interactive-demo
nodes:
  - id: start
    uses: "@script"
    with: {interpreter: python3, script: a.py}
  - id: left
    uses: "@script"
    with: {interpreter: python3, script: a.py}
  - id: right
    uses: "@script"
    with: {interpreter: python3, script: a.py}
  - id: join
    uses: "@script"
    with: {interpreter: python3, script: a.py}
edges: [[start,left],[start,right],[left,join],[right,join]]
`;

test('chat-applied drafts open an interactive canvas despite missing resources and restore exact selection',async({page})=>{
  const fixture=await startFixture();
  try {
    await writeFile(join(fixture.root,'workflow.yaml'),source);
    await fixture.openWorkspace(page);
    await page.getByRole('textbox',{name:'Message',exact:true}).fill('call workflow {"action":"apply","workflow_id":"demo","source_path":"workflow.yaml","expected_revision":0}');
    await page.getByRole('button',{name:/^Send/}).click();
    await expect(page.locator('[data-workflow-thumbnail] svg')).toBeVisible();
    expect(await page.locator('[data-workflow-thumbnail] svg').evaluate(svg=>svg.getBoundingClientRect().width<=svg.closest('[data-workflow-thumbnail]').getBoundingClientRect().width+1)).toBe(true);
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await expect(studio.locator('[data-node-id]')).toHaveCount(4);
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await expect(studio.getByRole('status')).toContainText('blocked');
    await expect(studio.getByRole('alert')).toContainText('a.py');
    await expect(studio.getByRole('button',{name:'Run workflow',exact:true})).toBeDisabled();
    const node=studio.locator('[data-node-id="left"]');
    await node.focus();await node.press('Enter');
    await expect(node).toHaveAttribute('aria-pressed','true');
    await expect(studio.locator('[data-node-id="start"]')).toHaveClass(/related/);
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    await studio.getByRole('button',{name:'Zoom in',exact:true}).click();
    const transform=await studio.locator('#stage').getAttribute('style');
    await expect.poll(()=>studio.locator('#stage').getAttribute('style')).toBe(transform);
    const scale=Number(/scale\(([^)]+)\)/.exec(transform)[1]);
    await expect.poll(()=>page.evaluate(expected=>Object.keys(localStorage).filter(k=>k.startsWith('gewu.viewstate.')).map(k=>JSON.parse(localStorage[k])).some(s=>Object.values(s.views??{}).some(v=>v.selected==='left'&&Math.abs(v.scale-expected)<.000001)),scale)).toBe(true);
    await page.reload();
    await expect(studio.locator('[data-node-id]')).toHaveCount(4);
    await expect(studio.locator('[data-node-id="left"]')).toHaveAttribute('aria-pressed','true');
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    // Zoom is restored exactly; a post-reload panel resize may legitimately
    // recenter the graph, so compare scale rather than exact translation.
    await expect.poll(async()=>Number(/scale\(([^)]+)\)/.exec(await studio.locator('#stage').getAttribute('style'))[1])).toBe(scale);
    await expect(studio.locator('[data-node-id="left"]')).toBeInViewport({ratio:.5});
    await studio.getByRole('button',{name:'Fit graph',exact:true}).click();
    await expect(studio.locator('[data-node-id="join"]')).toBeInViewport({ratio:.5});
    await expect(studio.locator('[data-node-id]')).toHaveCount(4);
    expect(fixture.requests.length).toBeLessThanOrEqual(2);
  } finally {await fixture.close();}
});

test('the supported 128-node canvas fits and hidden Studio views pause backend polling',async({page})=>{
  const fixture=await startFixture();const operations=[];
  page.on('websocket',socket=>socket.on('framesent',({payload})=>{try{const message=JSON.parse(String(payload));if(message.plugin?.action==='workflow')operations.push(message.plugin.workflow.action);}catch{}}));
  try{
    const nodes=Array.from({length:128},(_,i)=>` - id: n${i}\n   uses: "@script"\n   with: {interpreter: python3, script: missing.py}\n`).join('');
    await writeFile(join(fixture.root,'large.yaml'),`schema_version: 1\nname: Large graph\nnodes:\n${nodes}`);
    await fixture.openWorkspace(page);
    const message=page.getByRole('textbox',{name:'Message',exact:true});
    await message.fill('call workflow {"action":"apply","workflow_id":"large","source_path":"large.yaml","expected_revision":0}');await page.getByRole('button',{name:/^Send/}).click();
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await expect(studio.locator('[data-node-id]')).toHaveCount(128);
    await studio.getByRole('button',{name:'Fit graph',exact:true}).click();
    expect(await studio.locator('#stage').evaluate(stage=>{const viewport=stage.parentElement.getBoundingClientRect(),graph=stage.getBoundingClientRect();return graph.width<=viewport.width+1 && graph.height<=viewport.height+1;})).toBe(true);
    await studio.locator('[data-node-id="n0"]').focus();await studio.locator('[data-node-id="n0"]').press('Enter');
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    await studio.getByRole('button',{name:'Fit graph',exact:true}).click();
    const overviewScale=Number(/scale\(([^)]+)\)/.exec(await studio.locator('#stage').getAttribute('style'))[1]);
    await expect.poll(()=>page.evaluate(expected=>Object.keys(localStorage).filter(k=>k.startsWith('gewu.viewstate.')).some(k=>Object.values(JSON.parse(localStorage[k]).views??{}).some(v=>v.selected==='n0'&&Math.abs(v.scale-expected)<.000001)),overviewScale)).toBe(true);
    await page.reload();
    await expect(studio.locator('[data-node-id="n0"]')).toHaveAttribute('aria-pressed','true');
    await expect.poll(async()=>Number(/scale\(([^)]+)\)/.exec(await studio.locator('#stage').getAttribute('style'))[1])).toBe(overviewScale);
    const visible=operations.filter(op=>op==='list_definitions').length;
    await expect.poll(()=>operations.filter(op=>op==='list_definitions').length).toBeGreaterThan(visible);
    await page.getByRole('tab',{name:'FILES',exact:true}).click();
    const hidden=operations.length;
    await page.waitForTimeout(2300); // Observe a full header-refresh interval while the frame is hidden.
    expect(operations.length).toBeLessThanOrEqual(hidden+1);
  }finally{await fixture.close();}
});

test('Studio resumes a crashed driver, preserves accepted files, downloads binary output and cancels another run',async({page})=>{
  test.setTimeout(120000);
  const fixture=await startFixture();
  try{
    await writeFile(join(fixture.root,'prepare.py'),"import json,sys\njson.load(sys.stdin)\nopen('blob.bin','wb').write(bytes(range(256))*2049)\nprint('{\"ready\":true}')\n");
    await writeFile(join(fixture.root,'wait.py'),`import json,sys,time,pathlib\nx=json.load(sys.stdin)\nassert pathlib.Path(x['inputs']['blob']['path']).read_bytes()==bytes(range(256))*2049\npathlib.Path(${JSON.stringify(join(fixture.root,'waiting'))}).write_text('ready')\nwhile not pathlib.Path(${JSON.stringify(join(fixture.root,'release'))}).exists(): time.sleep(.05)\nprint('{"passed":false,"score":0}')\n`);
    await writeFile(join(fixture.root,'recover.yaml'),`schema_version: 1\nname: recoverable\nnodes:\n - id: prepare\n   uses: "@script"\n   with: {interpreter: python3, script: prepare.py}\n   outputs:\n     result: {type: json}\n     blob: {type: file, path: blob.bin}\n - id: wait\n   uses: "@script"\n   with: {interpreter: python3, script: wait.py}\n   inputs: {blob: {from: prepare.blob}}\n   outputs: {result: {type: json}}\n   policy: {max_attempts: 3}\n`);
    await fixture.openWorkspace(page);
    const message=page.getByRole('textbox',{name:'Message',exact:true});
    await message.fill('call workflow {"action":"apply","workflow_id":"recover","source_path":"recover.yaml","expected_revision":0}');await page.getByRole('button',{name:/^Send/}).click();
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    const studio=page.frameLocator('iframe[title="Workflow Studio"]');
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await expect(studio.getByRole('button',{name:'Run workflow',exact:true})).toBeEnabled();
    await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    await expect.poll(async()=>{try{return await readFile(join(fixture.root,'waiting'),'utf8');}catch{return '';}}).toBe('ready');
    await studio.locator('[data-node-id="prepare"]').click();
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    const before=await studio.locator('#stage').getAttribute('style');
    await expect(studio.getByRole('status')).toContainText('running');
    const [bx,by,bs]=/translate\(([-\d.]+)px, ([-\d.]+)px\) scale\(([^)]+)\)/.exec(before).slice(1).map(Number);
    // Polling may resample layout by a fraction of a pixel; it must not reset the view.
    await expect.poll(async()=>{
      const [x,y,s]=/translate\(([-\d.]+)px, ([-\d.]+)px\) scale\(([^)]+)\)/.exec(await studio.locator('#stage').getAttribute('style')).slice(1).map(Number);
      return Math.abs(x-bx)<=1&&Math.abs(y-by)<=1&&Math.abs(s-bs)<1e-9;
    }).toBe(true);
    await fixture.restart({crash:true});await page.reload();
    await expect(studio.getByRole('button',{name:'Resume run',exact:true})).toBeEnabled();
    await expect(studio.getByRole('status')).toContainText('interrupted');
    await studio.getByRole('button',{name:'Resume run',exact:true}).click();
    await writeFile(join(fixture.root,'release'),'go');
    // Recovery honors the previous driver's 30-second lease before retrying it.
    await expect(studio.getByRole('status')).toContainText('succeeded',{timeout:45000});
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    await studio.locator('[data-node-id="prepare"]').click();
    const downloaded=page.waitForEvent('download',{timeout:15000});
    await studio.getByRole('button',{name:'Download blob',exact:true}).click();
    const download=await downloaded;
    expect(await readFile(await download.path())).toEqual(Buffer.alloc(256*2049).map((_,i)=>i%256));
    await studio.getByRole('button',{name:'Canvas',exact:true}).click();
    await studio.locator('[data-node-id="wait"]').click();
    await studio.getByRole('button',{name:'Read output result',exact:true}).click();
    await expect(studio.locator('#output')).toContainText('"passed":false');
    await studio.getByRole('button',{name:'Toggle workflow library',exact:true}).click();
    await studio.getByRole('button',{name:'recoverable · r1',exact:true}).click();
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await expect(studio.getByRole('button',{name:'Run workflow',exact:true})).toBeEnabled();
    // A second script waits again; cancellation must not erase the first run.
    await writeFile(join(fixture.root,'wait.py'),"import json,sys,time\njson.load(sys.stdin)\ntime.sleep(60)\nprint('{}')\n");
    await studio.getByRole('button',{name:'Check workflow',exact:true}).click();
    await studio.getByRole('button',{name:'Run workflow',exact:true}).click();
    await expect(studio.getByRole('button',{name:'Cancel run',exact:true})).toBeEnabled();
    await studio.getByRole('button',{name:'Cancel run',exact:true}).click();
    await expect(studio.getByRole('status')).toContainText('failed');
    await expect(studio.getByRole('status')).toContainText('cancellation requested');
  }catch(error){console.log(fixture.log());throw error;}finally{await fixture.close();}
});

test('opening a new session does not auto-open the workspace Workflow Studio',async({page})=>{
  const fixture=await startFixture();
  const showSessions=async()=>{
    const button=page.getByRole('button',{name:'Open sidebar',exact:true});
    if(await button.isVisible())await button.click();
  };
  try{
    await writeFile(join(fixture.root,'a.py'),"import json,sys\njson.load(sys.stdin)\nprint('{}')\n");
    await writeFile(join(fixture.root,'workflow.yaml'),`schema_version: 1\nname: session-studio\nnodes:\n - id: start\n   uses: "@script"\n   with: {interpreter: python3, script: a.py}\n`);
    await fixture.openWorkspace(page);
    const message=page.getByRole('textbox',{name:'Message',exact:true});
    await message.fill('call workflow {"action":"apply","workflow_id":"session-studio","source_path":"workflow.yaml","expected_revision":0}');
    await page.getByRole('button',{name:/^Send/}).click();
    await page.getByRole('button',{name:'Open workflow',exact:true}).click();
    await expect(page.frameLocator('iframe[title="Workflow Studio"]').locator('[data-node-id="start"]')).toBeVisible();
    await showSessions();
    const original=await page.locator('[data-session-tab][aria-selected="true"], [data-session-tab]').first().getAttribute('data-session-tab');
    await page.locator('[data-session-new]').click();
    await page.locator('[data-new-session-create]').first().click();
    await expect(page.locator('[data-session-tab]')).toHaveCount(2);
    await expect(page.frameLocator('iframe[title="Workflow Studio"]').locator('[data-node-id="start"]')).toHaveCount(0);
    await showSessions();
    await page.locator(`[data-session-tab="${original}"]`).click();
    // The session that did show Studio may reattach it…
    await expect(page.frameLocator('iframe[title="Workflow Studio"]').locator('[data-node-id="start"]')).toBeVisible();
    // …while the session that never opened it stays quiet.
    const created=await page.locator('[data-session-tab]').evaluateAll((tabs,original)=>tabs.map(t=>t.dataset.sessionTab).find(id=>id!==original),original);
    await showSessions();
    await page.locator(`[data-session-tab="${created}"]`).click();
    await expect(page.frameLocator('iframe[title="Workflow Studio"]').locator('[data-node-id="start"]')).toHaveCount(0);
  }finally{await fixture.close();}
});
