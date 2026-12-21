import {expect,test} from '@playwright/test';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {reply,startFixture} from './fixtures.mjs';

test('a jump-to-latest arrow appears away from the bottom and returns on click',async({page})=>{
  const long=Array.from({length:120},(_,i)=>`Paragraph ${i} of the long answer.`).join('\n\n');
  const fixture=await startFixture({disabled:true,respond:(_turn,res)=>reply(res,long)});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Write a long answer');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Paragraph 119');

    const transcript=page.locator('#transcript');
    const button=page.getByRole('button',{name:'Scroll to latest',exact:true});
    const atBottom=()=>transcript.evaluate(node=>node.scrollHeight-node.scrollTop-node.clientHeight<2);

    await expect.poll(atBottom).toBe(true);
    await expect(button).toBeHidden();

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await expect(button).toBeVisible();
    expect(await atBottom()).toBe(false);

    await button.click();
    await expect(button).toBeHidden();
    await expect.poll(atBottom).toBe(true);
  } finally {await fixture.close();}
});

test('submitting a prompt shows the newest message when the reader is in history',async({page})=>{
  const long=Array.from({length:120},(_,i)=>`Paragraph ${i} of the long answer.`).join('\n\n');
  let replies=0;
  const fixture=await startFixture({disabled:true,respond:(_turn,res)=>reply(res,++replies===1 ? long : 'Follow-up answer complete.')});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    const transcript=page.locator('#transcript');
    const button=page.getByRole('button',{name:'Scroll to latest',exact:true});
    const atBottom=()=>transcript.evaluate(node=>node.scrollHeight-node.scrollTop-node.clientHeight<2);
    await expect(transcript).toContainText('connected');
    await prompt.fill('Write a long answer');
    await prompt.press('Enter');
    await expect(transcript).toContainText('Paragraph 119');
    await expect(page.locator('.session-row.active')).not.toHaveClass(/\bbusy\b/);
    await expect(page.locator('#interrupt')).toBeHidden();
    await expect.poll(atBottom).toBe(true);

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await expect(button).toBeVisible();
    await prompt.fill('Show me the newest message');
    await prompt.press('Enter');
    const newest=transcript.locator('.block.user').last();
    await expect(newest).toContainText('Show me the newest message');
    await expect.poll(()=>newest.evaluate(node=>{
      const view=node.closest('#transcript').getBoundingClientRect();
      const box=node.getBoundingClientRect();
      return box.top>=view.top-1&&box.bottom<=view.bottom+1;
    })).toBe(true);
    await expect.poll(atBottom).toBe(true);
    await expect(button).toBeHidden();

    await expect(transcript).toContainText('Follow-up answer complete');
    await expect.poll(atBottom).toBe(true);
    await expect(button).toBeHidden();
  } finally {await fixture.close();}
});

test('the jump-to-latest arrow animates to the bottom instead of teleporting',async({page})=>{
  const long=Array.from({length:120},(_,i)=>`Paragraph ${i} of the long answer.`).join('\n\n');
  const fixture=await startFixture({disabled:true,respond:(_turn,res)=>reply(res,long)});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Write a long answer');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Paragraph 119');

    const transcript=page.locator('#transcript');
    const button=page.getByRole('button',{name:'Scroll to latest',exact:true});
    const atBottom=()=>transcript.evaluate(node=>node.scrollHeight-node.scrollTop-node.clientHeight<2);

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await expect(button).toBeVisible();

    // Sample each painted frame: a teleport would jump straight to the end on
    // the first frame, the animation should climb in between.
    const samples=await page.evaluate(()=>new Promise(resolve=>{
      const node=document.getElementById('transcript');
      document.getElementById('scroll-bottom').click();
      const seen=[node.scrollTop];
      const tick=()=>{
        seen.push(node.scrollTop);
        if(seen.length>=8) resolve(seen);
        else requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
    }));
    expect(samples[0]).toBe(0);
    expect(new Set(samples).size).toBeGreaterThan(2);
    expect(samples).toEqual([...samples].sort((a,b)=>a-b));
    await expect.poll(atBottom).toBe(true);
    await expect(button).toBeHidden();
  } finally {await fixture.close();}
});

test('the jump-to-latest arrow stays hidden for the whole animation',async({page})=>{
  const long=Array.from({length:120},(_,i)=>`Paragraph ${i} of the long answer.`).join('\n\n');
  const fixture=await startFixture({disabled:true,respond:(_turn,res)=>reply(res,long)});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Write a long answer');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Paragraph 119');

    const transcript=page.locator('#transcript');
    const button=page.getByRole('button',{name:'Scroll to latest',exact:true});

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await expect(button).toBeVisible();

    // Intermediate frames are far from the bottom; the arrow must not flash
    // back while the jump is in flight.
    const hiddenEveryFrame=await page.evaluate(()=>new Promise(resolve=>{
      const node=document.getElementById('transcript');
      const btn=document.getElementById('scroll-bottom');
      document.getElementById('scroll-bottom').click();
      let frames=0;
      const tick=()=>{
        frames+=1;
        if(!btn.hidden) return resolve(false);
        if(frames>=6) return resolve(true);
        requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
    }));
    expect(hiddenEveryFrame).toBe(true);
    await expect(button).toBeHidden();
  } finally {await fixture.close();}
});

test('jump-to-latest is instant under reduced motion',async({page})=>{
  const long=Array.from({length:120},(_,i)=>`Paragraph ${i} of the long answer.`).join('\n\n');
  const fixture=await startFixture({disabled:true,respond:(_turn,res)=>reply(res,long)});
  try {
    await page.emulateMedia({reducedMotion:'reduce'});
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Write a long answer');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Paragraph 119');

    const transcript=page.locator('#transcript');
    const button=page.getByRole('button',{name:'Scroll to latest',exact:true});
    const atBottom=()=>transcript.evaluate(node=>node.scrollHeight-node.scrollTop-node.clientHeight<2);

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await expect(button).toBeVisible();
    expect(await page.evaluate(()=>{
      const node=document.getElementById('transcript');
      document.getElementById('scroll-bottom').click();
      return node.scrollHeight-node.scrollTop-node.clientHeight;
    })).toBeLessThanOrEqual(1);
    await expect(button).toBeHidden();
    await expect.poll(atBottom).toBe(true);
  } finally {await fixture.close();}
});

test('jump-to-latest reaches the bottom after scrolling into paged history',async({page})=>{
  const fixture=await startFixture({disabled:true,respond:(_turn,res)=>reply(res,'Seed answer')});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Seed the history');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Seed answer');

    // Grow the saved conversation past two pages so returning to the live
    // edge evicts blocks the reader loaded above the initial window.
    const db=new DatabaseSync(join(fixture.home,'test.db'));
    db.exec('PRAGMA busy_timeout = 10000');
    const owner=db.prepare('SELECT session_id FROM memory_messages LIMIT 1').get().session_id;
    const insert=db.prepare('INSERT INTO memory_messages(session_id,content) VALUES (?,?)');
    for(let index=0;index<250;index++) insert.run(owner,JSON.stringify({role:'assistant',content:`saved row ${index}`,reasoning:null,replay:null,tool_calls:null}));
    db.close();
    await fixture.restart();
    await page.reload();

    const transcript=page.locator('#transcript');
    const button=page.getByRole('button',{name:'Scroll to latest',exact:true});
    const atBottom=()=>transcript.evaluate(node=>node.scrollHeight-node.scrollTop-node.clientHeight<2);
    const rendered=()=>page.locator('#transcript .block.assistant, #transcript .tool-row').count();
    await expect(transcript).toContainText('saved row 249');
    await expect(transcript).not.toContainText('saved row 0');

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await expect.poll(rendered).toBeGreaterThan(150);
    await expect(button).toBeVisible();

    await transcript.evaluate(node=>{node.scrollTop=0;});
    await button.click();
    await expect.poll(atBottom).toBe(true);
    await expect(button).toBeHidden();
    expect(await rendered()).toBeLessThanOrEqual(150);
  } finally {await fixture.close();}
});
