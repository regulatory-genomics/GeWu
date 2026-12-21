import {expect,test} from '@playwright/test';
import {startFixture} from './fixtures.mjs';

test('model menu groups models under endpoint headings',async({page})=>{
  const off={base_url:'http://127.0.0.1:1/v1',api_key:'test-only'};
  const fixture=await startFixture({disabled:true,extraModels:{fast:{provider:'openai-compatible'}},extraEndpoints:{
    east:{...off,models:{shared:{provider:'openai-compatible'}}},
    west:{...off,models:{alpha:{provider:'openai-compatible'},shared:{provider:'openai-compatible'}}},
  }});
  try {
    await page.goto(fixture.url);
    const model=page.locator('#model-control');
    const menu=page.locator('#model-menu');
    await expect(model).toContainText('fixture');
    await model.click();
    const groups=menu.getByRole('group');
    await expect(groups).toHaveCount(3);
    await expect(menu.locator('.model-group-label')).toHaveText(['east','local','west']);
    await expect(groups.nth(0)).toHaveAccessibleName(/^east$/i);
    await expect(groups.nth(0).getByRole('menuitemradio')).toHaveText(['shared']);
    await expect(groups.nth(1)).toHaveAccessibleName(/^local$/i);
    await expect(groups.nth(1).getByRole('menuitemradio')).toHaveText(['fast','fixture']);
    await expect(groups.nth(2)).toHaveAccessibleName(/^west$/i);
    await expect(groups.nth(2).getByRole('menuitemradio')).toHaveText(['alpha','shared']);
    await expect(menu.getByRole('menuitemradio',{checked:true})).toHaveText('fixture');
    await page.keyboard.press('ArrowDown');
    await expect(groups.nth(2).getByRole('menuitemradio',{name:'alpha'})).toBeFocused();
    await groups.nth(2).getByRole('menuitemradio',{name:'alpha'}).click();
    await expect(menu).toBeHidden();
    await expect(model).toContainText('alpha');
    await model.click();
    await expect(menu.getByRole('group',{name:/^west$/i}).getByRole('menuitemradio',{checked:true})).toHaveText('alpha');
    await menu.getByText('Thinking level').click();
    await expect(menu.getByRole('group')).toHaveCount(0);
    await expect(menu.getByRole('menuitemradio',{checked:true})).toBeVisible();
  } finally {
    await fixture.close();
  }
});
