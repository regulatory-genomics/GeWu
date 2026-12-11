import {expect,test} from '@playwright/test';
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
