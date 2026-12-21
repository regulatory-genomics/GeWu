import {createInspector} from './inspector.mjs';
import {createTrace} from './trace.mjs';
const $=id=>document.getElementById(id);
let port,context,seq=0,epoch=0,target=null,data=null,selected=null,view={x:0,y:0,scale:1},saved={views:{}},checked=null;
let timer,busy=false,backoff=1000,lastHeaders=0,definitionCursor=null,runCursor=null,outputCursor=null,pendingSave=null,savingState=false;
let outputReader=null,selectedConfiguration=null;
const viewRound=new Map();
let follow=false,lastFollow=null;
const inspector=createInspector({workflow,getTarget:()=>target,getSelected:()=>selected,onTab:tab=>{saved.inspectorTab=tab;remember();}});
const trace=createTrace({workflow,onLocate:id=>{setPane('canvas');selectNode(id,{center:true});}});
const pending=new Map(),nodeElements=new Map();
const key=()=>JSON.stringify(target?.kind==='definition'?['definition',target.workflow_id,target.revision]:['run',target?.run_id]);
const text=(tag,value,className='')=>{const element=document.createElement(tag);element.textContent=value??'';if(className)element.className=className;return element;};
function rpc(method,params={}) {
  return new Promise((resolve,reject)=>{
    const id=++seq;
    const timeout=setTimeout(()=>{pending.delete(id);reject(Error('Studio disconnected or request timed out'));},65000);
    pending.set(id,{resolve,reject,timeout});port.postMessage({id,method,params,viewEpoch:context.viewEpoch});
  });
}
async function workflow(args){const result=await rpc('workflow',{workflow:args});if(!result.ok)throw Error(result.error?.message??'Workflow unavailable');return result.data;}
function fail(error){$('errors').hidden=false;$('errors').textContent=error.message??String(error);}
function clearError(){$('errors').hidden=true;$('errors').textContent='';}
function setPane(pane){document.body.dataset.pane=pane;for(const button of $('pane-tabs').children)button.setAttribute('aria-pressed',String(button.dataset.pane===pane));}
for(const button of $('pane-tabs').children)button.onclick=()=>{setPane(button.dataset.pane);if(button.dataset.pane==='canvas'&&selected)centerNode(selected);};
function centerNode(id){const p=data?.layout.nodes.find(n=>n.id===id),width=$('viewport').clientWidth,height=$('viewport').clientHeight;if(!p||!width||!height)return;viewportSize={width,height};view.x=width/2-(p.x+p.width/2)*view.scale;view.y=height/2-(p.y+p.height/2)*view.scale;transform();remember();}
function state(){return {...view,selected};}
function remember(){
  if(!target)return;
  saved.views[key()]=state();saved.target=target;
  // Keep layout state within the host's 16 KiB limit; full workflow history stays on the server.
  const keys=Object.keys(saved.views);for(const old of keys.slice(0,Math.max(0,keys.length-12)))delete saved.views[old];
  pendingSave=JSON.parse(JSON.stringify(saved));
  if(!savingState)flushSaves();
}
async function flushSaves(){
  savingState=true;
  try{while(pendingSave){const snapshot=pendingSave;pendingSave=null;try{await rpc('saveState',{state:snapshot});}catch(error){fail(error);}}}
  finally{savingState=false;}
}
function transform(){
  $('stage').style.transform=`translate(${view.x}px, ${view.y}px) scale(${view.scale})`;
  $('zoom').textContent=`${Math.round(view.scale*100)}%`;
}
function fit(){if(!data?.layout)return;setPane('canvas');const bounds=$('viewport').getBoundingClientRect();viewportSize={width:bounds.width,height:bounds.height};view.scale=Math.max(.005,Math.min(1,(bounds.width-32)/data.layout.width,(bounds.height-32)/data.layout.height));view.x=(bounds.width-data.layout.width*view.scale)/2;view.y=(bounds.height-data.layout.height*view.scale)/2;transform();remember();}
function zoom(factor,x=$('viewport').clientWidth/2,y=$('viewport').clientHeight/2){const scale=Math.min(3,Math.max(.005,view.scale*factor)),ratio=scale/view.scale;view.x=x-(x-view.x)*ratio;view.y=y-(y-view.y)*ratio;view.scale=scale;transform();remember();}
function updateSelection(){
  const related=new Set(selected?[selected]:[]);
  if(selected) for(const reverse of [false,true]) {
    const visited=new Set([selected]),queue=[selected];
    for(let i=0;i<queue.length;i++)for(const [from,to] of data.graph.edges){const a=reverse?to:from,b=reverse?from:to;if(a===queue[i]&&!visited.has(b)){visited.add(b);related.add(b);queue.push(b);}}
  }
  for(const [id,element] of nodeElements){element.setAttribute('aria-pressed',String(id===selected));element.classList.toggle('related',related.has(id)&&id!==selected);}
  for(const path of $('edges').querySelectorAll('path'))path.classList.toggle('related',!!selected&&related.has(path.dataset.from)&&related.has(path.dataset.to));
}
async function selectNode(id,{center=false,restore=false}={}){
  if(!data?.graph.nodes.some(n=>n.id===id))return;
  selected=id;selectedConfiguration=null;$('node-title').textContent=id;inspector.clear();$('node-details').textContent='Loading node…';outputs(id);updateSelection();const generation=epoch;
  const zoomed=!restore&&view.scale<.8;
  if(zoomed)view.scale=.85;
  if(zoomed||center)centerNode(id);
  else remember();
  if(innerWidth<1100&&!center&&!restore)setPane('node');
  try {
    await rpc('selectWorkflow',{target,nodeId:id});
    const detail=await workflow({action:'inspect_node',target,node_id:id});
    if(generation!==epoch||selected!==id)return;
    $('node-title').textContent=id;
    selectedConfiguration=detail;inspector.render(detail);trace.select(id);
  }catch(error){if(generation===epoch)fail(error);}
}
function renderNodeDetails(){
  if(!selectedConfiguration||!selected)return;
  const attempts=data.run?.nodes.find(n=>n.id===selected);
  if(attempts)inspector.update(attempts);
}
function selectedActivation(node,round){
  const activations=node?.activations??[];
  if(!activations.length)return null;
  return round?activations.find(a=>a.round===round)??null:activations.at(-1);
}
function outputs(id){
  $('outputs').replaceChildren();$('output').textContent='';$('more-output').hidden=true;outputReader=null;
  $('output-panel').hidden=true;
  const node=data?.run?.nodes.find(n=>n.id===id),activation=selectedActivation(node,viewRound.get(id));
  if(target?.kind!=='run'||activation?.status!=='accepted')return;
  $('output-panel').hidden=false;
  const label=activation.round?` from round ${activation.round}`:'';
  for(const port of data.graph.nodes.find(n=>n.id===id)?.outputs??[]){
    const button=text('button',`Read output ${port}${label}`);button.onclick=()=>readOutput(id,port,false,0,activation).catch(fail);
    const download=text('button',`Download ${port}${label}`);download.onclick=()=>readOutput(id,port,true,0,activation).catch(fail);
    $('outputs').append(button,download);
  }
}
async function readOutput(node,port,download,cursor=0,activation=selectedActivation(data?.run?.nodes.find(n=>n.id===node),viewRound.get(node))){
  const runId=target.run_id,generation=epoch,identity={activationId:activation?.activation_id??null,attempt:activation?.attempts?.at(-1)?.number??null};
  if(download){await rpc('downloadWorkflowOutput',{runId,node,port,...identity});return;}
  if(!cursor||!outputReader||outputReader.runId!==runId||outputReader.node!==node||outputReader.port!==port||outputReader.activationId!==identity.activationId)outputReader={runId,node,port,...identity,verified:null,decoder:new TextDecoder()};
  const reader=outputReader;
    const result=await workflow({action:'read_output',run_id:runId,node,port,activation_id:identity.activationId,attempt:identity.activationId?identity.attempt:null,cursor,limit:65536});
    if(generation!==epoch||target?.run_id!==runId||selected!==node)return;
    const current=JSON.stringify([result.bytes,result.sha256,result.origin]);
    if(reader.verified&&reader.verified!==current)throw Error('Output identity changed between chunks');reader.verified=current;
    const bytes=Uint8Array.from(atob(result.content_base64),c=>c.charCodeAt(0));
    $('output').textContent=(cursor?$('output').textContent:'')+reader.decoder.decode(bytes,{stream:result.next_cursor!==null});$('more-output').hidden=result.next_cursor===null;outputCursor=result.next_cursor;$('more-output').onclick=()=>readOutput(node,port,false,outputCursor,activation).catch(fail);
}
function renderGraph(initial=false){
  const {graph,layout}=data;if(!graph||!layout)return;
  $('empty').hidden=true;
  const ids=new Set(graph.nodes.map(n=>n.id));
  for(const [id,element] of nodeElements)if(!ids.has(id)){element.remove();nodeElements.delete(id);}
  const statuses=new Map((data.run?.nodes??[]).map(n=>[n.id,n.status]));
  for(const geometry of layout.nodes){
    const node=graph.nodes.find(n=>n.id===geometry.id);let element=nodeElements.get(node.id);
    if(!element){element=text('button','');element.className='workflow-node';element.dataset.nodeId=node.id;element.append(text('strong',node.id),text('small',''),text('small',''));element.onclick=()=>selectNode(node.id);$('nodes').append(element);nodeElements.set(node.id,element);}
    element.style.left=`${geometry.x}px`;element.style.top=`${geometry.y}px`;element.style.width=`${geometry.width}px`;element.style.height=`${geometry.height}px`;
    const index=graph.nodes.indexOf(node),blocked=data.diagnostics?.some(d=>d.path?.startsWith(`nodes[${index}]`));
    const status=statuses.get(node.id)??(blocked?'blocked':'draft');element.dataset.status=status;
    const runNode=data.run?.nodes.find(n=>n.id===node.id),round=viewRound.get(node.id)??runNode?.round,activation=selectedActivation(runNode,round),attempt=activation?.attempts.at(-1);
    element.querySelectorAll('small')[0].textContent=node.model??node.agent;
    const elapsed=attempt?.started_ms!=null?` · ${Math.round(((attempt.ended_ms??Date.now())-attempt.started_ms)/1000)}s`:'';
    const rounds=runNode?.activations?.length>1?` · round ${activation?.round??round}/${data.graph.loops?.find(l=>l.body.includes(node.id))?.max_rounds??'?'}`:'';
    element.querySelectorAll('small')[1].textContent=`${status}${rounds}${runNode?.status==='pending'&&runNode.waiting_for?.length?` · waits: ${runNode.waiting_for.join(', ')}`:''}${attempt?` · #${attempt.number}`:''}${elapsed}`;element.setAttribute('aria-label',`${node.id} · ${status}${rounds}`);
  }
  const geometryKey=JSON.stringify(layout.edges);
  if($('edges').dataset.geometry!==geometryKey){
    $('edges').replaceChildren();$('edges').dataset.geometry=geometryKey;
    for(const edge of layout.edges){const path=document.createElementNS('http://www.w3.org/2000/svg','path');path.setAttribute('d',edge.d);path.dataset.from=edge.from;path.dataset.to=edge.to;$('edges').append(path);}
  }
  $('stage').style.width=`${layout.width}px`;$('stage').style.height=`${layout.height}px`;
  $('edges').setAttribute('width',layout.width);$('edges').setAttribute('height',layout.height);
  if(selected&&!ids.has(selected))selected=null;updateSelection();
  if(initial){if(saved.views[key()])transform();else{view.scale=.85;if(layout.width*view.scale<$('viewport').clientWidth-32&&layout.height*view.scale<$('viewport').clientHeight-32){view.x=($('viewport').clientWidth-layout.width*view.scale)/2;view.y=($('viewport').clientHeight-layout.height*view.scale)/2;viewportSize={width:$('viewport').clientWidth,height:$('viewport').clientHeight};transform();}else centerNode(data.run?.progress?.active[0]?.id??graph.entry);}if(selected)selectNode(selected,{restore:true});}
  const active=data.run?.progress?.active??[];
  if(follow&&active.length&&lastFollow!==active[0].id){lastFollow=active[0].id;centerNode(lastFollow);}
  const identity=target.kind==='run'?`${data.run.name} · ${target.run_id}${data.definition?` · revision ${data.definition.revision}`:''}`:`${data.name} · revision ${target.revision}`;
  $('identity').textContent=identity;
  const runStatus=data.run?.status==='running'&&!data.run.running?'interrupted · resumable':data.run?.status==='running'?'running':data.run?.status;
  $('status').textContent=data.run?`${runStatus==='succeeded'?'Execution completed · succeeded':runStatus}${data.run.cancel_requested?' · cancellation requested':''}`:`Draft · ${data.execution_check==='not_checked'?'not checked in this view':data.execution_check}`;
  const loopSummaries=Object.entries(data.run?.progress?.loops??{}).map(([id,state])=>`${id}: ${state.status} ${state.history.length}/${state.max_rounds}`);
  $('progress').textContent=data.run?`${data.run.progress.accepted}/${data.run.progress.total} accepted · ${data.run.progress.activations_total} activations · ${active.length} active · ${data.run.progress.failed} failed${loopSummaries.length?` · ${loopSummaries.join(' · ')}`:''}`:'';
  $('current-activity').textContent=active.length?`Active: ${active.map(n=>`${n.id} · ${n.status} · attempt ${n.attempts.at(-1)?.number??1}`).join('  /  ')}`:data.run?.status==='running'?'Waiting for dependencies or execution resources':'';
  $('package-identity').textContent=data.run?`Package ${data.run.package_digest}`:'Check resolves resources; Run freezes a separate package.';
  $('check').hidden=target.kind!=='definition';$('run').hidden=target.kind!=='definition';$('run').disabled=!checked||target.kind!=='definition';$('check').disabled=target.kind!=='definition';
  $('cancel').hidden=!data.run||data.run.status!=='running';$('resume').hidden=!data.run||data.run.status!=='running'||data.run.running;
  $('cancel').disabled=!data.run||data.run.status!=='running'||data.run.cancel_requested;
  $('resume').disabled=!data.run||data.run.status!=='running'||data.run.running||data.run.cancel_requested;
  if(data.run?.error)fail(Error(data.run.error));
  if(target.kind==='run'){renderNodeDetails();if(selected&&data.run.nodes.find(n=>n.id===selected)?.status==='accepted'&&$('output-panel').hidden)outputs(selected);}
  if($('team').hidden===false)renderTeam();
  renderResults();
}
function renderResults(){
  const summary=$('results-summary'),review=$('results-review'),actions=$('results-actions');
  summary.replaceChildren();review.replaceChildren();actions.replaceChildren();$('results-output').textContent='';
  if(target?.kind!=='run'||!data.run)return;
  summary.append(text('p',`${data.run.name} · ${data.run.status} · ${data.run.progress.accepted}/${data.run.progress.total} accepted`,''));
  for(const [id,state] of Object.entries(data.run.progress.loops??{})){
    const last=state.history?.at(-1);
    summary.append(text('p',`${id}: ${state.status} · round ${state.history?.length??0}/${state.max_rounds}`,'muted'));
    if(last?.review?.feedback)review.append(text('p',`Latest review (${last.review.decision}): ${last.review.feedback}`,''));
    for(const issue of last?.review?.issues??[])if(issue.blocking)review.append(text('p',`Blocking ${issue.id}: ${issue.message}`,'warning'));
  }
  if(data.run.error)review.append(text('p',data.run.error,'warning'));
  const candidates=(data.run.nodes??[]).filter(n=>n.activations?.length&&data.graph.nodes.find(g=>g.id===n.id)?.outputs?.length);
  for(const node of candidates.slice(-3)){
    const activation=node.activations.at(-1),button=text('button',`Open ${node.id} result${activation.round?` (round ${activation.round})`:''}`);
    button.onclick=()=>{viewRound.set(node.id,activation.round);setPane('node');selectNode(node.id);};
    actions.append(button);
  }
  $('results-output').hidden=actions.childNodes.length>0;
}
function renderTeam(){
  $('team').replaceChildren();
  for(const node of data?.graph.nodes??[]){if(!node.agent.startsWith('@basic_agent'))continue;const item=text('article','');const button=text('button',node.id);button.onclick=()=>selectNode(node.id,{center:true});item.append(button,text('p',`${node.model??'Host default model'} · ${node.base??'build'}`));$('team').append(item);}
  if(!$('team').childNodes.length)$('team').append(text('p','No agent nodes. @script nodes run trusted host scripts (Linux only); they are not team members.'));
}
async function openTarget(next){
  clearError();if(target)remember();
  document.body.classList.remove('library-open');
  target=next;epoch++;checked=null;selected=null;selectedConfiguration=null;data=null;lastFollow=null;nodeElements.clear();$('nodes').replaceChildren();$('edges').replaceChildren();delete $('edges').dataset.geometry;inspector.clear();trace.clear();setPane('canvas');
  const previous=saved.views[key()];view=previous?{x:previous.x,y:previous.y,scale:previous.scale}:{x:0,y:0,scale:1};selected=previous?.selected??null;
  $('node-title').textContent='Select a node';$('node-details').textContent='';$('outputs').replaceChildren();$('output').textContent='';$('more-output').hidden=true;
  const generation=epoch;const args=next.kind==='definition'?{action:'get_definition',workflow_id:next.workflow_id,revision:next.revision}:{action:'get',run_id:next.run_id,compact:true};
  const result=await workflow(args);if(generation!==epoch)return;data=result;if(next.kind==='run')trace.open(next.run_id,data.run,data.graph);renderGraph(true);remember();lastHeaders=0;
}
function listButton(label,targetValue){const button=text('button',label);button.onclick=()=>openTarget(targetValue).catch(fail);return button;}
async function headers({moreDefinitions=false,moreRuns=false}={}){
  const generation=epoch;
  const definitions=await workflow({action:'list_definitions',...(moreDefinitions?{before:definitionCursor}:{})});
  if(generation!==epoch)return;
  if(!moreDefinitions)$('definitions').replaceChildren();
  for(const d of definitions.definitions)$('definitions').append(listButton(`${d.name} · r${d.revision}`,{kind:'definition',workflow_id:d.workflow_id,revision:d.revision}));
  definitionCursor=definitions.next_cursor;$('more-definitions').hidden=definitionCursor===null;
  const runs=await workflow({action:'list',...(moreRuns?{before:runCursor}:{}),...(target?.kind==='definition'?{workflow_id:target.workflow_id}:{})});
  if(generation!==epoch)return;
  if(!moreRuns)$('runs').replaceChildren();
  for(const run of runs.runs)$('runs').append(listButton(`${run.name} · ${run.run_id} · ${run.status}`,{kind:'run',run_id:run.run_id}));
  runCursor=runs.next_cursor;$('more-runs').hidden=runCursor===null;
  lastHeaders=Date.now();
}
async function poll(){
  if(busy)return;busy=true;
  try {
    if(!document.hidden&&await rpc('isVisible')){
      const generation=epoch;
      if(target?.kind==='run'&&data?.run?.status==='running'){
        const result=await workflow({action:'get',run_id:target.run_id,compact:true});if(generation===epoch){data=result;renderGraph();}
      }
      if(generation===epoch&&target?.kind==='run'&&data?.run)await trace.refresh(data.run);
      if(Date.now()-lastHeaders>=2000)await headers();backoff=1000;
    }
  }catch(error){fail(error);backoff=Math.min(backoff*2,10000);}finally{busy=false;clearTimeout(timer);timer=setTimeout(poll,backoff);}
}
$('check').onclick=async()=>{
  const generation=epoch;
  checked=null;$('run').disabled=true;$('check').disabled=true;
  try{
    clearError();
    const result=await workflow({action:'check_definition',workflow_id:target.workflow_id,revision:target.revision});
    if(generation!==epoch)return;
    checked=result.execution_check==='ready'?result.package_digest:null;data=result;renderGraph();
    if(result.diagnostics.length)fail(Error(result.diagnostics.map(d=>`${d.path}: ${d.message}`).join('\n')));
  }catch(error){if(generation===epoch){checked=null;$('check').disabled=target?.kind!=='definition';fail(error);}}
};
$('run').onclick=async()=>{const generation=epoch,definition=target;try{$('run').disabled=true;const runId=`wf-${Date.now()}-${Math.random().toString(16).slice(2,10)}`;const result=await workflow({action:'run',workflow_id:definition.workflow_id,revision:definition.revision,run_id:runId,expected_package_digest:checked});if(generation===epoch)await openTarget({kind:'run',run_id:result.run_id});}catch(error){checked=null;fail(error);}};
for(const action of ['cancel','resume'])$(action).onclick=async()=>{try{await workflow({action,run_id:target.run_id});clearTimeout(timer);poll();}catch(error){fail(error);}};
$('source').onclick=async()=>{const generation=epoch;try{const definition=target.kind==='definition'?target:data.definition;if(!definition)throw Error('Legacy standalone run: inspect its saved package with workflow get');let cursor=0,content='',decoder=new TextDecoder();do{const result=await workflow({action:'read_definition',workflow_id:definition.workflow_id,revision:definition.revision,cursor});if(generation!==epoch)return;content+=decoder.decode(Uint8Array.from(atob(result.content_base64),c=>c.charCodeAt(0)),{stream:result.next_cursor!==null});cursor=result.next_cursor;}while(cursor!==null);$('node-title').textContent='Saved definition source';$('node-details').textContent=content;}catch(error){fail(error);}};
$('team-toggle').onclick=()=>{setPane('canvas');$('team').hidden=!$('team').hidden;$('team-toggle').setAttribute('aria-pressed',String(!$('team').hidden));renderTeam();};
$('library-toggle').onclick=()=>{if(innerWidth<1100)document.body.classList.toggle('library-open');else document.body.classList.toggle('library-closed');saved.libraryClosed=document.body.classList.contains('library-closed');remember();};
$('follow').onclick=()=>{follow=!follow;lastFollow=null;$('follow').setAttribute('aria-pressed',String(follow));saved.follow=follow;renderGraph();remember();};
$('zoom-in').onclick=()=>zoom(1.2);$('zoom-out').onclick=()=>zoom(1/1.2);$('fit').onclick=fit;
$('more-definitions').onclick=()=>headers({moreDefinitions:true}).catch(fail);$('more-runs').onclick=()=>headers({moreRuns:true}).catch(fail);
$('viewport').addEventListener('wheel',event=>{event.preventDefault();const box=$('viewport').getBoundingClientRect();zoom(Math.exp(-event.deltaY*.0015),event.clientX-box.left,event.clientY-box.top);},{passive:false});
let drag=null;
$('viewport').addEventListener('pointerdown',event=>{if(event.button!==0||event.target.closest('button'))return;follow=false;$('follow').setAttribute('aria-pressed','false');drag={x:event.clientX,y:event.clientY,startX:view.x,startY:view.y};$('viewport').setPointerCapture(event.pointerId);});
$('viewport').addEventListener('pointermove',event=>{if(!drag)return;view.x=drag.startX+event.clientX-drag.x;view.y=drag.startY+event.clientY-drag.y;transform();});
for(const event of ['pointerup','pointercancel','lostpointercapture'])$('viewport').addEventListener(event,()=>{if(drag){drag=null;remember();}});
$('viewport').addEventListener('keydown',event=>{if(event.target!==$('viewport'))return;const moves={ArrowLeft:[30,0],ArrowRight:[-30,0],ArrowUp:[0,30],ArrowDown:[0,-30]};if(moves[event.key]){event.preventDefault();view.x+=moves[event.key][0];view.y+=moves[event.key][1];transform();remember();}else if(['+','=','-','0'].includes(event.key)){event.preventDefault();if(event.key==='0')fit();else zoom(event.key==='-'?1/1.2:1.2);}});
let viewportSize=null;
new ResizeObserver(([entry])=>{
  const {width,height}=entry.contentRect;
  if(!width||!height)return;
  const previous=viewportSize;viewportSize={width,height};
  if(previous&&data){view.x+=(width-previous.width)/2;view.y+=(height-previous.height)/2;transform();remember();}
}).observe($('viewport'));
window.addEventListener('pagehide',()=>{clearTimeout(timer);for(const p of pending.values()){clearTimeout(p.timeout);p.reject(Error('View closed'));}pending.clear();});
window.addEventListener('message',async event=>{
  if(port||event.source!==parent||event.data?.type!=='gewu.view.bound'||event.ports.length!==1)return;
  context=event.data.context;port=event.ports[0];port.onmessage=({data:reply})=>{const call=pending.get(reply.id);if(!call)return;pending.delete(reply.id);clearTimeout(call.timeout);if(reply.error)call.reject(Error(reply.error));else call.resolve(reply.result);};port.start();
  saved={views:{},...context.state};follow=!!saved.follow;$('follow').setAttribute('aria-pressed',String(follow));document.body.classList.toggle('library-closed',!!saved.libraryClosed);if(saved.inspectorTab)inspector.setTab(saved.inspectorTab);
  try{if(saved.target){await openTarget(saved.target);if(saved.focusNode){const node=saved.focusNode;delete saved.focusNode;await selectNode(node,{center:true});}}else{$('status').textContent='Create a workflow in chat';if(innerWidth<1100)document.body.classList.add('library-open');}await headers();}catch(error){fail(error);}poll();
});
parent.postMessage({type:'gewu.view.ready'},'*');
