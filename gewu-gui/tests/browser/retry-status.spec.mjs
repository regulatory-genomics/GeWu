import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';

test('status bar counts down a provider retry instead of showing thinking',async({page})=>{
  let calls=0;
  const fixture=await startFixture({async respond(turn,res) {
    calls++;
    if (calls === 1) {
      res.writeHead(503, {'content-type':'application/json','retry-after':'4'})
        .end(JSON.stringify({error:{message:'service temporarily overloaded'}}));
      return;
    }
    res.writeHead(200, {'content-type':'text/event-stream'});
    const send=(delta,finish=null)=>res.write(`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:finish}]})}\n\n`);
    send({role:'assistant',content:'Back online.'});
    send({},'stop');
    res.end('data: [DONE]\n\n');
  }});
  try {
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('retry please');
    await prompt.press('Enter');

    const alert=page.locator('#alerts .alert[data-retry-remaining]');
    await expect(alert).toContainText('retrying in');
    const phase=page.locator('#status .phase.retry[data-retry-remaining]');
    await expect(phase).toBeVisible();
    await expect(phase).toContainText(/Retry in \d+s/);
    await expect(page.locator('#status .phase')).not.toContainText('Thinking');
    expect(await phase.evaluate(el=>getComputedStyle(el).textTransform)).toBe('none');
    const colors=await phase.locator('.dot').evaluate(dot=>{
      const probe=document.createElement('span');
      probe.style.background='var(--accent)';
      dot.parentElement.appendChild(probe);
      const accent=getComputedStyle(probe).backgroundColor;
      probe.remove();
      return {dot:getComputedStyle(dot).backgroundColor,accent};
    });
    expect(colors.dot).not.toBe(colors.accent);

    const first=Number(await phase.getAttribute('data-retry-remaining'));
    await expect.poll(
      async()=>Number(await phase.getAttribute('data-retry-remaining')),
      {timeout:3500},
    ).toBeLessThan(first);

    await expect(page.getByText('Back online.',{exact:true})).toBeVisible();
    await expect(page.locator('#status .phase.retry')).toHaveCount(0);
  } finally {
    await fixture.close();
  }
});
