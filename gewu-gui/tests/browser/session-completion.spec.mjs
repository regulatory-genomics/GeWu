import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';

const chunk=(delta,reason=null)=>`data: ${JSON.stringify({id:'fixture',model:'fixture',object:'chat.completion.chunk',choices:[{index:0,delta,finish_reason:reason}]})}\n\n`;

test('a turn that finishes in the background leaves a flat accent dot until opened',async({page})=>{
  let release;
  const gate=new Promise(resolve=>{release=resolve;});
  const fixture=await startFixture({disabled:true,async respond(turn,res) {
    res.writeHead(200,{'content-type':'text/event-stream'});
    res.write(chunk({role:'assistant',content:'Gated answer started.'}));
    await gate;
    res.write(chunk({content:' Gated answer done.'}));
    res.end(chunk({},'stop')+'data: [DONE]\n\n');
  }});
  try {
    await page.setViewportSize({width:1440,height:900});
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Start a gated turn');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Gated answer started.');

    const cwdRow=page.locator('[data-session-workspace-group="cwd"] .session-row');
    await expect(cwdRow.locator('.session-spinner[aria-label="working"]')).toHaveCount(1);
    await expect(cwdRow.locator('.session-done')).toHaveCount(0);

    // Leave the turn running in the background.
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await expect(cwdRow.locator('.session-spinner[aria-label="working"]')).toHaveCount(1);

    release();
    await expect(cwdRow.locator('.session-done[aria-label="finished"]')).toHaveCount(1);
    await expect(cwdRow.locator('.session-spinner')).toHaveCount(0);
    // One marker per row: the unseen finished turn uses the pulse's tint but
    // is flat, not another pulse, so it survives reduced motion.
    const style=await cwdRow.locator('.session-done').evaluate(el=>{
      const s=getComputedStyle(el);
      return {animation:s.animationName,shadow:s.boxShadow,background:s.backgroundColor};
    });
    expect(style.animation).toBe('none');
    expect(style.shadow).toBe('none');
    expect(style.background).toBe('rgb(79, 209, 197)');
    await expect(page.locator('[data-session-workspace-group="other"] .session-done')).toHaveCount(0);

    // Opening the session acknowledges the completion.
    await cwdRow.locator('[data-session-tab]').click();
    await expect(cwdRow).toHaveClass(/\bactive\b/);
    await expect(page.locator('.session-done')).toHaveCount(0);
    await expect(page.locator('#transcript')).toContainText('Gated answer done.');
    await page.screenshot({path:test.info().outputPath('session-completion-1440.png')});
  } finally {
    release();
    await fixture.close();
  }
});

test('a running turn keeps its pulse across reload while another session is active',async({page})=>{
  let release;
  const gate=new Promise(resolve=>{release=resolve;});
  const fixture=await startFixture({disabled:true,async respond(turn,res) {
    res.writeHead(200,{'content-type':'text/event-stream'});
    res.write(chunk({role:'assistant',content:'Gated answer started.'}));
    await gate;
    res.write(chunk({content:' Gated answer done.'}));
    res.end(chunk({},'stop')+'data: [DONE]\n\n');
  }});
  try {
    await page.goto(fixture.url);
    const prompt=page.getByRole('textbox',{name:'Message',exact:true});
    await expect(page.locator('#transcript')).toContainText('connected');
    await prompt.fill('Start a gated turn');
    await prompt.press('Enter');
    await expect(page.locator('#transcript')).toContainText('Gated answer started.');
    const cwdRow=page.locator('[data-session-workspace-group="cwd"] .session-row');
    await expect(cwdRow.locator('.session-spinner[aria-label="working"]')).toHaveCount(1);

    // Leave the turn running in a background session, then reload.
    await page.getByRole('button',{name:'New session in other',exact:true}).click();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await page.reload();
    await expect(page.locator('[data-session-workspace-group="other"] .session-row.active')).toHaveCount(1);
    await expect(cwdRow.locator('.session-spinner[aria-label="working"]')).toHaveCount(1);

    // Opening the restored background session keeps its live transcript.
    await cwdRow.locator('[data-session-tab]').click();
    await expect(cwdRow).toHaveClass(/\bactive\b/);
    await expect(page.locator('#transcript')).toContainText('Gated answer started.');
    await expect(cwdRow.locator('.session-spinner[aria-label="working"]')).toHaveCount(1);
    release();
    await expect(page.locator('#transcript')).toContainText('Gated answer done.');
    await expect(page.locator('.session-spinner')).toHaveCount(0);
  } finally {
    release?.();
    await fixture.close();
  }
});
