import {expect,test} from '@playwright/test';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

const text=message=>typeof message.content==='string'?message.content:(message.content??[]).map(part=>part.text??'').join('');
const gated='printf before; while [ ! -f release ]; do sleep .02; done; printf after';

function respond(turn,res) {
  const user=turn.messages.findLastIndex(message=>message.role==='user');
  const asked=text(turn.messages[user]);
  const ran=turn.messages.slice(user+1).some(message=>message.role==='tool');
  const tool=asked.includes('start job')&&!ran;
  const delta=tool
    ? {tool_calls:[{index:0,id:'job',type:'function',function:{name:'bash',arguments:JSON.stringify({command:gated,run_in_background:true})}}]}
    : {content:'Parent is free'};
  res.writeHead(200,{'content-type':'text/event-stream'});
  for (const [d,reason] of [[delta,null],[{},tool?'tool_calls':'stop']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
  res.end('data: [DONE]\n\n');
}

async function startJob(page) {
  const prompt=page.getByRole('textbox',{name:'Message'});
  await expect(prompt).toBeEnabled();
  await prompt.fill('start job');
  await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();
  await prompt.press('Enter');
  await expect(page.locator('#transcript').getByText('Parent is free',{exact:true}).first()).toBeVisible();
}

test('the chip and row pulse show a running job until it completes',async({page})=>{
  const fixture=await startFixture({respond});
  try {
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await startJob(page);
    const chip=page.locator('#jobs-chip');
    await expect(chip).toBeVisible();
    await expect(chip).toHaveText('1 background job');
    // The idle phase yields its slot to the job chip.
    await expect(page.locator('#status .status-inner #jobs-chip')).toBeVisible();
    await expect(page.locator('#status .phase')).toBeHidden();
    // One pulse per row: the job borrows the busy heartbeat, no second badge.
    const row=page.locator('[data-session-workspace-group="cwd"] .session-row');
    await expect(row.locator('.session-spinner[aria-label="background job running"]')).toHaveCount(1);
    await expect(page.locator('.session-jobs')).toHaveCount(0);
    await expect(page.getByRole('button',{name:'1 background job running',exact:true})).toBeVisible();
    await chip.click();
    const menu=page.locator('#jobs-menu');
    await expect(menu).toBeVisible();
    await expect(menu.locator('.jobs-menu-row')).toHaveCount(1);
    await expect(menu.locator('.jobs-menu-row')).toContainText('running');
    await menu.locator('.jobs-menu-row').click();
    const dialog=page.getByRole('dialog',{name:'Bash job'});
    await expect(dialog.getByRole('status')).toContainText('running');
    await dialog.getByRole('button',{name:'Close',exact:true}).click();
    await expect(page.locator('#jobs-menu')).toBeHidden();
    await writeFile(join(fixture.root,'release'),'go');
    await expect(page.locator('[data-bash-completion]')).toContainText('succeeded');
    await expect(chip).toBeHidden();
    await expect(page.locator('.session-spinner')).toHaveCount(0);
    await expect(page.locator('[data-job-status]')).toHaveText('succeeded');
  } finally {await fixture.close();}
});

test('reload restores the indicator from the reconnect snapshot',async({page})=>{
  const fixture=await startFixture({respond});
  try {
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await startJob(page);
    await expect(page.locator('#jobs-chip')).toHaveText('1 background job');
    await page.reload();
    await expect(page.locator('#jobs-chip')).toHaveText('1 background job');
    await expect(page.locator('#status .status-inner #jobs-chip')).toBeVisible();
    await expect(
      page.locator('[data-session-workspace-group="cwd"] .session-row .session-spinner[aria-label="background job running"]')
    ).toHaveCount(1);
    await writeFile(join(fixture.root,'release'),'go');
    await expect(page.locator('[data-bash-completion]')).toContainText('succeeded');
    await expect(page.locator('#jobs-chip')).toBeHidden();
  } finally {await fixture.close();}
});

test('reload restores a background job pulse on a non-active session',async({page})=>{
  const fixture=await startFixture({respond});
  try {
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await startJob(page);
    const cwdRow=page.locator('[data-session-workspace-group="cwd"] .session-row');
    await expect(cwdRow.locator('.session-spinner[aria-label="background job running"]')).toHaveCount(1);
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await page.reload();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await expect(cwdRow.locator('.session-spinner[aria-label="background job running"]')).toHaveCount(1);
    await writeFile(join(fixture.root,'release'),'go');
    await expect(page.locator('.session-spinner')).toHaveCount(0);
  } finally {await fixture.close();}
});

test('the chip follows the active conversation',async({page})=>{
  const fixture=await startFixture({respond});
  try {
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    await startJob(page);
    const chip=page.locator('#jobs-chip');
    await expect(chip).toHaveText('1 background job');
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    // The new conversation is idle with no jobs of its own.
    await expect(chip).toBeHidden();
    await expect(page.locator('[data-session-workspace-group="cwd"] .session-row .session-spinner')).toHaveCount(1);
    await startJob(page);
    await expect(chip).toHaveText('1 background job');
    await expect(page.locator('.session-row .session-spinner')).toHaveCount(2);
    await writeFile(join(fixture.root,'release'),'go');
    await writeFile(join(fixture.other,'release'),'go');
    await expect(chip).toBeHidden();
    await expect(page.locator('.session-spinner')).toHaveCount(0);
  } finally {await fixture.close();}
});

test('the chip steps aside while the conversation is thinking',async({page})=>{
  let release;
  const held=new Promise(resolve=>{release=resolve;});
  const holdAfterTool=async(turn,res)=>{
    const user=turn.messages.findLastIndex(message=>message.role==='user');
    const asked=text(turn.messages[user]);
    const ran=turn.messages.slice(user+1).some(message=>message.role==='tool');
    if (asked.includes('start job')&&!ran) {
      const delta={tool_calls:[{index:0,id:'job',type:'function',function:{name:'bash',arguments:JSON.stringify({command:gated,run_in_background:true})}}]};
      res.writeHead(200,{'content-type':'text/event-stream'});
      for (const [d,reason] of [[delta,null],[{},'tool_calls']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
      res.end('data: [DONE]\n\n');
      return;
    }
    await held;
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [d,reason] of [[{content:'Parent is free'},null],[{},'stop']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    res.end('data: [DONE]\n\n');
  };
  const fixture=await startFixture({respond:holdAfterTool});
  try {
    await page.goto(fixture.url);
    await expect(page.locator('#transcript')).toContainText('connected');
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('start job');
    await prompt.press('Enter');
    // The job runs, but the turn is still thinking: only that phase shows.
    await expect(page.locator('[data-job-status]')).toHaveText('running');
    await expect(page.locator('#status .phase.busy')).toBeVisible();
    await expect(page.locator('#jobs-chip')).toBeHidden();
    await expect(
      page.locator('[data-session-workspace-group="cwd"] .session-row .session-spinner[aria-label="working"]')
    ).toHaveCount(1);
    await expect(page.locator('.session-jobs')).toHaveCount(0);
    release();
    await expect(page.locator('#transcript').getByText('Parent is free',{exact:true}).first()).toBeVisible();
    // Idle again: the job chip takes the phase slot, still one pulse per row.
    await expect(page.locator('#jobs-chip')).toBeVisible();
    await expect(page.locator('#status .status-inner #jobs-chip')).toBeVisible();
    await expect(page.locator('#status .phase')).toBeHidden();
    await expect(
      page.locator('[data-session-workspace-group="cwd"] .session-row .session-spinner[aria-label="background job running"]')
    ).toHaveCount(1);
    await writeFile(join(fixture.root,'release'),'go');
    await expect(page.locator('#jobs-chip')).toBeHidden();
    await expect(page.locator('.session-spinner')).toHaveCount(0);
  } finally {await fixture.close();}
});
