import {expect,test} from '@playwright/test';
import {writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {startFixture} from './fixtures.mjs';

const text=message=>typeof message.content==='string'?message.content:(message.content??[]).map(part=>part.text??'').join('');

test('background work uses compact notices and collapsed details live and after reload',async({page},testInfo)=>{
  const fixture=await startFixture({respond(turn,res){
    const user=turn.messages.findLastIndex(message=>message.role==='user');
    const completion=/^Background bash (\S+):/.exec(text(turn.messages[user]));
    const ran=turn.messages.slice(user+1).some(message=>message.role==='tool');
    const tool=ran?null:completion?['bash_output',{job_id:completion[1]}]:['bash',{command:'while [ ! -f compact-release ]; do sleep .02; done; printf BACKGROUND_DONE',run_in_background:true}];
    const delta=tool?{tool_calls:[{index:0,id:completion?'read-output':'launch',type:'function',function:{name:tool[0],arguments:JSON.stringify(tool[1])}}]}:{content:completion?'The background check passed.':'The background check is running.'};
    res.writeHead(200,{'content-type':'text/event-stream'});
    for (const [d,reason] of [[delta,null],[{},tool?'tool_calls':'stop']]) res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta:d,finish_reason:reason}]})}\n\n`);
    res.end('data: [DONE]\n\n');
  }});
  try {
    await fixture.restoreWorkspace(page);
    const prompt=page.getByRole('textbox',{name:'Message'});
    await expect(prompt).toBeEnabled();
    await prompt.fill('Run a background check');
    await expect(page.getByRole('button',{name:/^Send/})).toBeEnabled();await prompt.press('Enter');
    await expect(page.getByText('The background check is running.',{exact:true})).toBeVisible();
    await expect(page.getByRole('button',{name:'Subagents',exact:true})).toHaveCount(0);
    await expect(page.locator('.tool-output')).toHaveCount(0);
    await writeFile(join(fixture.root,'compact-release'),'go');
    await expect(page.getByText('The background check passed.',{exact:true})).toBeVisible();
    const notice=page.locator('.block.activity');
    await expect(notice).toContainText('Background task completed');
    await expect(page.locator('.block.user')).toHaveCount(1);
    await expect(page.locator('#transcript')).not.toContainText('Read the output with');
    await expect(page.locator('.tool-output')).toHaveCount(0);
    const notification=fixture.requests.find(turn=>turn.messages.some(message=>message.role==='user'&&text(message).startsWith('Background bash ')));
    const job=text(notification.messages.filter(message=>message.role==='user').at(-1)).match(/^Background bash (\S+):/)[1];
    await expect(page.locator('[data-bash-completion]')).not.toContainText(job);
    expect(text(notification.messages.filter(message=>message.role==='user').at(-1))).toContain(`bash_output(job_id=${job})`);
    expect(fixture.requests).toHaveLength(4);

    const outputRow=page.locator('.tool-row').filter({hasText:'Background output'});
    await outputRow.click();
    await expect(page.locator('.tool-output')).toContainText('BACKGROUND_DONE');
    await expect(page.locator('.tool-output')).toContainText(job);
    await outputRow.click();
    await notice.getByRole('button',{name:'View output',exact:true}).click();
    const inspector=page.getByRole('dialog',{name:'Bash job'});
    await expect(inspector.locator('pre')).toHaveText('BACKGROUND_DONE');
    await inspector.getByRole('button',{name:'Close',exact:true}).click();
    await page.reload();
    await expect(notice).toContainText('Background task completed');
    await expect(page.locator('.block.user')).toHaveCount(1);
    await expect(page.locator('.tool-output')).toHaveCount(0);
    await expect(page.locator('#transcript')).not.toContainText('Read the output with');
    expect(fixture.requests).toHaveLength(4);

    for (const [name,width,height] of [['desktop',1280,820],['mobile',390,844]]) {
      await page.setViewportSize({width,height});
      if(width<800) {
        await expect(page.locator('#session-sidebar')).toBeHidden();
        await expect(page.locator('#drawer-backdrop')).toBeHidden();
      }
      await notice.scrollIntoViewIfNeeded();
      const bounds=await notice.boundingBox();
      expect(bounds.height).toBeLessThan(64);
      expect(bounds.x).toBeGreaterThanOrEqual(0);
      expect(bounds.x+bounds.width).toBeLessThanOrEqual(width);
      await expect(notice.getByRole('button',{name:'View output',exact:true})).toBeInViewport();
      expect(await notice.evaluate(node=>parseFloat(getComputedStyle(node).fontSize))).toBeLessThanOrEqual(12);
      expect(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth)).toBe(true);
      await page.screenshot({path:testInfo.outputPath(`${name}.png`)});
    }
  } finally {await fixture.close();}
});
