import {expect,test} from '@playwright/test';
import {createServer,connect} from 'node:net';
import {once} from 'node:events';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {port,startFixture} from './fixtures.mjs';

for(const timing of ['running','finished']) {
test(`a ${timing} automatic continuation survives the result-to-observer handoff`,async({page})=>{
  let release;
  const gate=new Promise(resolve=>{release=resolve;});
  let allowHandoff;
  const handoffGate=new Promise(resolve=>{allowHandoff=resolve;});
  const fixture=await startFixture({async respond(turn,res){
    const text=message=>typeof message.content==='string'?message.content:(message.content??[]).map(part=>part.text??'').join('');
    const completion=turn.messages.some(message=>message.role==='user'&&text(message).startsWith('Background bash '));
    const launch=!turn.messages.some(message=>message.role==='tool');
    res.writeHead(200,{'content-type':'text/event-stream'});
    const send=(delta,finish_reason=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason}]})}\n\n`);
    if(!launch&&!completion) await handoffGate;
    if(completion&&timing==='running') await gate;
    send(launch?{tool_calls:[{index:0,id:'job',type:'function',function:{name:'bash',arguments:JSON.stringify({command:'printf ready; while [ ! -f handoff-release ]; do sleep .01; done',run_in_background:true})}}]}:{content:completion?'Automatic continuation finished.':'Parent is free'});
    send({},launch?'tool_calls':'stop');res.end('data: [DONE]\n\n');
  }});
  const sockets=new Set();
  let released=false,owner,snapshot,gateError,gui;

  async function request(payload) {
    const socket=connect(fixture.tcp,'127.0.0.1');
    sockets.add(socket);
    try {
      await once(socket,'connect');
      socket.write(JSON.stringify(payload)+'\n');
      let data='';
      for await(const chunk of socket) {
        data+=chunk;
        if(data.includes('\n')) return JSON.parse(data.split('\n')[0]);
      }
      throw Error('probe disconnected before reply');
    } finally {socket.destroy();sockets.delete(socket);}
  }

  const proxy=createServer(downstream=>{
    const upstream=connect(fixture.tcp,'127.0.0.1');
    for(const socket of [upstream,downstream]) {
      sockets.add(socket);
      socket.on('error',()=>{});
      socket.on('close',()=>sockets.delete(socket));
    }
    upstream.on('close',()=>downstream.destroy());
    downstream.on('close',()=>upstream.destroy());
    let incoming='',outgoing='',finished=false;
    downstream.on('data',chunk=>{
      incoming+=chunk;
      while(incoming.includes('\n')) {
        const index=incoming.indexOf('\n'),line=incoming.slice(0,index);
        incoming=incoming.slice(index+1);
        const value=JSON.parse(line);
        if(finished&&value.op==='usage'&&!released) {
          released=true;
          (async()=>{
            await handoffGate;
            await writeFile(join(fixture.root,'handoff-release'),'go');
            await expect.poll(async()=>{
              const reply=await request({id:'jobs',op:'list_bash_jobs',session_id:owner});
              return reply.jobs?.[0]?.status;
            }).toBe('succeeded');
            if(timing==='finished') {
              await expect.poll(async()=>{
                const reply=await request({id:'history',op:'get_session',session_id:owner});
                return JSON.stringify(reply.messages);
              }).toContain('Automatic continuation finished.');
            } else await expect.poll(()=>fixture.requests.length).toBe(3);
          })().catch(error=>{gateError=error;}).finally(()=>upstream.write(line+'\n'));
        } else upstream.write(line+'\n');
      }
    });
    upstream.on('data',chunk=>{
      outgoing+=chunk;
      while(outgoing.includes('\n')) {
        const index=outgoing.indexOf('\n'),line=outgoing.slice(0,index);
        outgoing=outgoing.slice(index+1);
        const value=JSON.parse(line);
        if(value.type==='result') {finished=true;owner=value.session_id;}
        if(value.type==='session_snapshot') snapshot=value;
        downstream.write(line+'\n');
      }
    });
  });
  try {
    proxy.listen(0,'127.0.0.1');
    await once(proxy,'listening');
    const guiPort=await port();
    gui=fixture.start(['gui','--port',String(guiPort),'--server',`tcp://127.0.0.1:${proxy.address().port}`]);
    await expect.poll(async()=>{
      try {return (await fetch(`http://127.0.0.1:${guiPort}/api/config`,{headers:{Host:`gui.gewu.localhost:${guiPort}`}})).status;}
      catch {return 0;}
    }).toBe(200);
    await page.goto(`http://gui.gewu.localhost:${guiPort}`);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await prompt.fill('call bash {"command":"printf ready; while [ ! -f handoff-release ]; do sleep .01; done","run_in_background":true}');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
    await prompt.press('Enter');
    const row=page.locator('.tool-row').first();
    await expect(row).toBeVisible();
    const originalBlock=await row.getAttribute('data-block');
    await row.click();
    await expect(page.locator('pre.tool-output')).toContainText('User cancellation does not trigger automatic continuation.');
    allowHandoff();
    await expect.poll(()=>snapshot?.bash_jobs?.[0]?.status).toBe('succeeded');
    expect(released).toBe(true);
    expect(gateError).toBeUndefined();
    await expect(page.locator('[data-bash-completion]')).toContainText('succeeded');
    await expect(page.locator('[data-job-status]')).toHaveText('succeeded');
    if(timing==='running') {
      expect(snapshot.busy).toBe(true);
      await expect(page.getByRole('button',{name:'Interrupt',exact:true})).toBeVisible();
      release();
    } else expect(snapshot.busy).toBe(false);
    await expect(page.getByText('Automatic continuation finished.',{exact:true})).toHaveCount(1);
    expect(await row.getAttribute('data-block')).toBe(originalBlock);
    await expect(page.locator('pre.tool-output')).toContainText('User cancellation does not trigger automatic continuation.');
    await expect(page.getByRole('button',{name:'Interrupt',exact:true})).toBeHidden();
    expect(fixture.requests).toHaveLength(3);
  } finally {
    allowHandoff();
    release();
    if(gui&&gui.exitCode===null&&gui.signalCode===null) {
      const exited=once(gui,'exit');
      gui.kill('SIGINT');
      const timer=setTimeout(()=>gui.kill('SIGKILL'),6500);
      await exited;clearTimeout(timer);
    }
    for(const socket of sockets) socket.destroy();
    await new Promise(resolve=>proxy.close(resolve));
    await fixture.close();
  }
});
}
