import {once} from 'node:events';
import {createServer as createHttp, get as httpGet} from 'node:http';
import {createServer as createTcp} from 'node:net';
import {spawn} from 'node:child_process';
import {cp, mkdtemp, readFile, mkdir, rm, symlink, writeFile} from 'node:fs/promises';
import {fileURLToPath} from 'node:url';
import {join} from 'node:path';

const repo = fileURLToPath(new URL('../../../', import.meta.url));
const binary = process.env.GEWU_BIN ?? join(repo,'target/debug/gewu');

/// Opt-in phase timings (`GEWU_TEST_TIMING=1`) so the per-test fixture cost
/// can be measured instead of guessed.
const timing = (label, from) => {
  if (process.env.GEWU_TEST_TIMING) console.log(`[gewu-fixture] ${label}: ${Date.now() - from}ms`);
};

async function port() {
  const server=createTcp(); server.listen(0,'127.0.0.1'); await once(server,'listening');
  const {port}=server.address(); server.close(); await once(server,'close'); return port;
}

export async function startFixture({packagePath, settings = {}, useDemo = !packagePath, disabled = false, marketplace, appOrigins = false, respond, installed, contextProvider = false, titleModel = 'off', extraModels = {}} = {}) {
  const startedAt = Date.now();
  const temp=await mkdtemp(join(process.env.GEWU_TEST_TMP ?? process.env.TMPDIR ?? '/tmp','gewu-addon-'));
  const root=join(temp,'workspace');
  const other=join(temp,'other');
  const pkg=installed?.package ?? join(temp,'plugin');
  for (const dir of [root,other]) { await mkdir(dir); await writeFile(join(dir,'example.txt'),'original text'); }
  if (installed) {
    // The host resolves the active generation and runtime from ~/.gewu, so use
    // the installed state instead of a source package or a PATH interpreter.
    await symlink(join(installed.home,'.gewu'),join(temp,'.gewu'),'dir');
  } else {
    await cp(packagePath ?? join(repo,'gewu-server/tests/fixtures/plugin-adapter'),pkg,{recursive:true});
  }
  const manifest=JSON.parse(await readFile(join(pkg,'plugin.json'),'utf8'));
  if (contextProvider) {
    manifest.scope = 'session';
    manifest.contextProvider = {tool:'context.get'};
    manifest.settingsSchema.properties.contextFixture = {type:'boolean'};
    manifest.views.push({...manifest.views[0], id:'session-context', title:'Demo Context', placement:'sidebar'});
    await writeFile(join(pkg,'plugin.json'), JSON.stringify(manifest));
  }
  if (useDemo && !installed) await cp(join(repo,'sdk/python/gewu_plugin.py'),join(pkg,'gewu_plugin.py'));
  const requests=[];
  let nativeStream;
  const provider=createHttp(async (req,res)=>{
    const chunks=[];
    for await (const chunk of req) chunks.push(chunk);
    const body=Buffer.concat(chunks).toString();
    const pathname=new URL(req.url,'http://fixture').pathname;
    if(appOrigins && pathname==='/native/app') {
      res.writeHead(200,{'content-type':'text/html','content-security-policy':`frame-ancestors ${req.headers['x-gewu-parent-origin']}`}).end('<!doctype html><body>Connecting…<script type="module" src="/native/app.mjs"></script>');return;
    }
    if(appOrigins && pathname==='/native/app.mjs') {
      res.writeHead(200,{'content-type':'text/javascript'}).end(`const b=JSON.parse(sessionStorage.getItem('gewu.app.binding'));window.addEventListener('message',e=>{if(e.source===parent&&e.origin===b.parentOrigin&&e.data?.type==='gewu.view.bound'&&e.ports.length===1)document.body.textContent='Native application connected';});parent.postMessage({type:'gewu.view.ready',viewId:b.viewId,nonce:b.nonce},b.parentOrigin);`);return;
    }
    if(appOrigins && pathname==='/native/range') {res.writeHead(206,{'content-type':'video/mp4','content-range':'bytes 1-3/6','accept-ranges':'bytes'}).end('bcd');return;}
    if(appOrigins && pathname==='/native/conditional') {
      const unchanged=req.headers['x-demo-key']==='native-secret'&&req.headers['if-none-match']==='"current"';
      res.writeHead(unchanged?304:412,{'etag':'"current"'}).end();return;
    }
    if (req.url === '/native/events') {
      if (req.headers['x-demo-key'] !== 'native-secret') {res.writeHead(401).end();return;}
      nativeStream=res;
      res.writeHead(200,{'content-type':'text/event-stream'}).write('data: first\n\n');
      return;
    }
    if (pathname === '/native/echo') {
      if (req.headers['x-demo-key'] !== 'native-secret') {res.writeHead(401).end();return;}
      if (req.headers.authorization || req.headers.cookie) {res.writeHead(400).end();return;}
      res.writeHead(200,{'content-type':'text/plain','set-cookie':'private=1','etag':'"next"'}).end(`Native service: ${JSON.parse(body).value}`);
      return;
    }
    if (appOrigins && pathname === '/native/redirect') {
      if (req.headers['x-demo-key'] !== 'native-secret') {res.writeHead(401).end();return;}
      res.writeHead(307, {location:'/native/echo?redirected=1'}).end();return;
    }
    if (req.url !== '/v1/chat/completions') {res.writeHead(404).end();return;}
    const turn=JSON.parse(body);
    requests.push(turn);
    if(respond) {await respond(turn,res);return;}
    const plugin=turn.tools?.find(t=>t.function.name.startsWith('plg_demo_echo_'));
    const openTool=turn.tools?.find(t=>t.function.name==='plugin_open');
    const humanUser=message=>message.role==='user'&&!(Array.isArray(message.content)&&/^Tool(?: '[^']*')? returned additional media:/.test(message.content[0]?.text??''));
    const lastUser=turn.messages.reduce((index,message,current) => humanUser(message) ? current : index, -1);
    const afterTool=lastUser >= 0 && turn.messages.slice(lastUser + 1).some(m=>m.role==='tool');
    const userMessages=turn.messages.filter(humanUser);
    const askedMessage=userMessages.at(-1);
    const asked=typeof askedMessage?.content==='string'
      ? askedMessage.content
      : (askedMessage?.content??[]).map(p=>p.text??'').join(' ');
    const send=(delta,finish_reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason}]})}\n\n`);
    res.writeHead(200,{'content-type':'text/event-stream'});
    // Any plugin conformance spec can say `call <tool> <json>`; the agent, not
    // the browser, is the surface that names plugin tools.
    const command = Array.isArray(askedMessage?.content) ? askedMessage.content.find(p => p.type === 'text')?.text ?? asked : asked;
    const askedCall = /^call\s+(\S+)\s+(\{[^\n]*\})$/m.exec(command.trim());
    if (asked.startsWith('Background bash ')) {
      send({role:'assistant',content:'Background result received.'});
      send({},'stop');
    } else if (askedCall && !afterTool) {
      const name = turn.tools?.find(t => t.function.name === askedCall[1]
        || t.function.name.endsWith(`.${askedCall[1]}`)
        || (t.function.name.startsWith('plg_') && t.function.name.includes(`_${askedCall[1]}_`)))?.function.name;
      if (name) {
        send({role:'assistant',tool_calls:[{index:0,id:'call-1',type:'function',function:{name,arguments:askedCall[2]}}]});
        send({},'tool_calls');
      } else {
        send({role:'assistant',content:`No tool named ${askedCall[1]}.`});
        send({},'stop');
      }
    } else if (openTool && asked.includes('open the demo') && !afterTool) {
      send({role:'assistant',tool_calls:[{index:0,id:'open-1',type:'function',function:{name:openTool.function.name,arguments:'{"pluginId":"demo"}'}}]});
      send({},'tool_calls');
    } else if (asked.includes('concurrency probe')) {
      send({role:'assistant',content:'session responsive while installing'});
      send({},'stop');
    } else if (plugin && !afterTool) {
      send({role:'assistant',tool_calls:[{index:0,id:'echo-1',type:'function',function:{name:plugin.function.name,arguments:'{"evidence":"adapter evidence"}'}}]});
      send({},'tool_calls');
    } else {
      send({role:'assistant',content:afterTool ? 'The adapter returned a result.' : 'No plugin tool selected.'});
      send({},'stop');
    }
    res.end('data: [DONE]\n\n');
  });
  provider.listen(0,'127.0.0.1');
  await once(provider,'listening');
  const origin=`http://127.0.0.1:${provider.address().port}`;
  const config=join(temp,'config.json');
  await writeFile(config,JSON.stringify({
    model:'local/fixture',title_model:titleModel,
    endpoints:{local:{base_url:`${origin}/v1`,api_key:'test-only',models:{fixture:{provider:'openai-compatible'},...extraModels}}},
    workspaces:{other},plugins:marketplace ? {} : {[manifest.id]:{package:installed ? '' : pkg,enabled:!disabled,settings:useDemo && !installed ? {service:origin, ...(contextProvider ? {contextFixture:true} : {})} : settings}},
  }));
  // Bind port zero in each listening process. Keep the assigned addresses for
  // restart tests, which reload the same browser origin and upstream session.
  let socket=0,tcp=0,http=0,gui=0,url;
  let output='';
  const childLogs=new WeakMap();
  // A private HOME keeps ~/.gewu/plugins out of the workspace's inventory.
  const env={...process.env,HOME:temp,GEWU_GUI_TOKEN:'',GEWU_SERVE_TOKEN:'',NO_PROXY:'127.0.0.1,localhost',no_proxy:'127.0.0.1,localhost'};
  for (const key of ['OPENAI_MODEL','GEWU_PROVIDER','OPENAI_API_KEY','OPENAI_BASE_URL','OPENAI_ENDPOINT']) delete env[key];
  if (marketplace) {
    Object.assign(env, await marketplace({temp, pkg}));
    delete env.GEWU_MARKETPLACE_ASSET_ORIGIN;
  }
  const start=(args)=>{
    const child=spawn(binary,['--no-update-check',...args],{cwd:root,env,stdio:['ignore','pipe','pipe']});
    childLogs.set(child,'');
    const record=data=>{
      childLogs.set(child,(childLogs.get(child)+data).slice(-24000));
      output=(output+data).slice(-24000);
    };
    child.on('error',err=>record(err.message));
    for (const channel of [child.stdout,child.stderr]) channel.on('data',record);
    return child;
  };
  const waitForLog=async(child,pattern)=>{
    for(let i=0;i<150;i++) {
      const match=childLogs.get(child).match(pattern);
      if(match) return match;
      if(!child.pid || child.exitCode!==null || child.signalCode!==null) break;
      await new Promise(resolve=>setTimeout(resolve,50));
    }
    throw Error(`GeWu fixture could not start:\n${childLogs.get(child)}`);
  };
  const guiUrl=async child=>{
    const [,address]=await waitForLog(child,/gewu-gui listening on (http:\/\/gui\.gewu\.localhost:\d+)\s/);
    const {port,host}=new URL(address);
    const req=httpGet({hostname:'127.0.0.1',port,path:'/api/config',headers:{Host:host},signal:AbortSignal.timeout(7500)});
    const [response]=await once(req,'response');
    response.resume();
    if(response.statusCode!==200) throw Error(`GUI configuration returned HTTP ${response.statusCode}`);
    return address;
  };
  const serve=()=>start(['serve','--llm-config',config,'--db-path',join(temp,'test.db'),'--ws-port',`${socket}`,'--tcp-port',`${tcp}`,'--http-port',`${http}`]);
  let server=serve();
  let guiChild;
  const stop=async()=>{
    for (const child of [guiChild,server]) {
      if (!child?.pid || child.exitCode!==null || child.signalCode!==null) continue;
      const stoppingAt = Date.now();
      const exit=once(child,'exit'); child.kill('SIGINT');
      const kill=setTimeout(()=>child.kill('SIGKILL'),6500);
      await exit; clearTimeout(kill);
      timing(`stop ${child === guiChild ? 'gui' : 'server'}`, stoppingAt);
    }
  };
  const close=async()=>{
    const closingAt = Date.now();
    await stop();
    provider.closeAllConnections();
    await new Promise(resolve=>provider.close(resolve));
    await rm(temp,{recursive:true,force:true});
    timing('close', closingAt);
    timing('lifetime', startedAt);
  };
  const ready=async()=>{
    socket=Number((await waitForLog(server,/WebSocket: ws:\/\/127\.0\.0\.1:(\d+)\s/))[1]);
    tcp=Number((await waitForLog(server,/TCP \(newline-delimited JSON\): 127\.0\.0\.1:(\d+)\s/))[1]);
    http=Number((await waitForLog(server,/HTTP downloads: http:\/\/127\.0\.0\.1:(\d+)\s/))[1]);
    timing('server-listening', startedAt);
    const explicit=appOrigins===true;
    for(let attempt=1;;attempt++) {
      // Explicit origin arguments include the port before the GUI binds.
      const requested=explicit && !gui ? await port() : gui;
      const origins=explicit ? ['--public-origin',`http://gui.gewu.localhost:${requested}`,'--plugin-app-origin-template',`http://{view}.apps.gewu.localhost:${requested}`] : [];
      guiChild=start(['gui','--port',String(requested),'--server',`ws://127.0.0.1:${socket}`,'--server-http',`http://127.0.0.1:${http}`,...origins]);
      timing('gui-spawned', startedAt);
      try {
        url=await guiUrl(guiChild);
      } catch(error) {
        if(explicit && !gui && attempt<3 && guiChild.exitCode!==null && /Address already in use/i.test(error.message)) continue;
        throw error;
      }
      gui=Number(new URL(url).port);
      timing('gui-http', startedAt);
      return;
    }
  };
  try { await ready(); timing('ready', startedAt); } catch (error) { await close(); throw error; }
  const restart=async({crash=false,newUpstream=false}={})=>{
    if(crash && server.exitCode===null && server.signalCode===null) {const exited=once(server,'exit');server.kill('SIGKILL');await exited;}
    await stop();
    guiChild=undefined;
    if (newUpstream) socket=tcp=http=0;
    server=serve();
    await ready();
  };
  const openWorkspace=async(page)=>{
    await page.goto(url);
    await page.locator('[data-session-new]').waitFor({state:'attached'});
    const sidebar=page.getByRole('button',{name:'Open sidebar',exact:true});
    const wasClosed=await sidebar.isVisible();
    if(wasClosed) await sidebar.click();
    await page.getByRole('button',{name:'Open workspace',exact:true}).click();
    await page.locator('[data-new-session-workspace="cwd"]').click();
    await page.locator('#session-workspace-picker').waitFor({state:'hidden'});
    if(wasClosed) await page.locator('[data-sessions-collapse]').click();
  };
  const restoreWorkspace=async(page, target=url)=>{
    const viewsKey=(await (await page.request.get(`${target}/api/config`)).json()).views_key;
    await page.addInitScript(({origin, viewsKey})=>{
      if(location.origin!==origin) return;
      const key=`gewu-open-views.v2:${viewsKey}`;
      if(sessionStorage.getItem(key)===null) {
        sessionStorage.setItem(key,JSON.stringify({tabs:[{session_id:null,workspace:'cwd'}],active:0}));
      }
    },{origin:target,viewsKey});
    await page.goto(target);
  };
  return {url,guiUrl,openWorkspace,restoreWorkspace,close,restart,root,other,home:temp,start,get tcp(){return tcp;},packagePath:pkg,requests,log:()=>output,manifest, finishNativeStream:()=>nativeStream.end('data: done\n\n')};
}

export function reply(response, text) {
  response.writeHead(200, {'content-type':'text/event-stream'});
  response.write(`data: ${JSON.stringify({id:'fixture',choices:[{index:0,delta:{role:'assistant',content:text},finish_reason:null}]})}\n\n`);
  response.end(`data: ${JSON.stringify({id:'fixture',choices:[{index:0,delta:{},finish_reason:'stop'}]})}\n\ndata: [DONE]\n\n`);
}

/// The files sidebar starts closed and remembers being opened, so a reload
/// leaves it open. Tests only need the Preview tab visible either way.
export async function openPreview(page) {
  const reveal = page.getByRole('button', {name: 'Show files'});
  if (await reveal.isVisible()) await reveal.click();
  await page.getByRole('tab', {name: 'PREVIEW'}).click();
}

export async function confirmDelete(page) {
  const dialog = page.locator('#delete-dialog');
  await dialog.getByRole('button', {name:'Delete', exact:true}).click();
  await dialog.waitFor({state:'hidden'});
}

export async function closeSession(page, row = '.session-row.active') {
  await page.locator(`${row} [data-session-menu]`).click();
  await page.locator('#session-menu').getByRole('menuitem', {name:'Close', exact:true}).click();
}
