import {expect, test} from '@playwright/test';
import {createHash, generateKeyPairSync, sign} from 'node:crypto';
import {once} from 'node:events';
import {createServer} from 'node:http';
import {execFile} from 'node:child_process';
import {mkdir, readFile, realpath, writeFile} from 'node:fs/promises';
import {join} from 'node:path';
import {promisify} from 'node:util';
import {openPreview, startFixture} from './fixtures.mjs';

const run = promisify(execFile);
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const canonical = value => Array.isArray(value) ? value.map(canonical)
  : value && typeof value === 'object'
    ? Object.fromEntries(Object.keys(value).sort().map(key => [key, canonical(value[key])])) : value;

test('the native Expert picker stays beside mode at narrow widths', async ({page}) => {
  const fixture = await startFixture();
  try {
    await page.goto(fixture.url);
    const picker = page.getByRole('combobox', {name:'Select Expert'});
    await expect(picker).toHaveAttribute('title', 'Select Expert: Basic');
    await picker.focus();
    for (const width of [1440, 320]) {
      await page.setViewportSize({width,height:720});
      const box = await picker.boundingBox();
      expect(box.width === 32).toBe(width === 320);
      expect(box.y).toBe((await page.locator('.mode-group').boundingBox()).y);
      expect(box.x + box.width).toBeLessThan(width);
      await expect(picker).toBeFocused();
    }
  } finally {
    await fixture.close();
  }
});

test('one install exposes a versioned Expert and its real skill and tool', async ({page}) => {
  test.skip(process.platform !== 'linux', 'Packaged CLI scope requires Linux');
  const assets = new Map();
  let failArchives = false;
  const http = createServer((req, res) => {
    if (failArchives && req.url.endsWith('.zip')) { res.writeHead(404).end(); return; }
    const bytes = assets.get(req.url);
    res.writeHead(bytes ? 200 : 404).end(bytes);
  });
  http.listen(0, '127.0.0.1');
  await once(http, 'listening');
  const origin = `http://127.0.0.1:${http.address().port}`;
  let fixture;
  try {
    fixture = await startFixture({experts: async ({temp}) => {
      const {privateKey, publicKey} = generateKeyPairSync('ed25519');
      const releases = [];
      async function release(kind, id, version, files, dependencies = []) {
        const name = `${kind}-${id.replaceAll('/', '-')}-${version}`;
        const root = join(temp, name);
        const inventory = {};
        for (const [name, [content, mode]] of Object.entries(files)) {
          const path = join(root, name);
          await mkdir(join(path, '..'), {recursive:true});
          await writeFile(path, content, {mode});
          inventory[name] = {sha256:sha(content), bytes:Buffer.byteLength(content), mode};
        }
        const archive = join(temp, `${name}.zip`);
        await run('zip', ['-q', archive, ...Object.keys(files)], {cwd:root});
        const bytes = await readFile(archive);
        const path = `/${name}.zip`;
        assets.set(path, bytes);
        releases.push({schema:'gewu.content-release/v2', kind, id, version,
          ...(kind === 'tool' ? {target:`${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}-unknown-linux-gnu`} : {}),
          artifact:{url:origin + path, sha256:sha(bytes), bytes:bytes.length}, manifest:inventory,
          dependencies, compatibility:{workflow_schema:4}, provenance:{description:'Custom methods and reader'}});
        return {ref:`${id}@${version}`, sha256:sha(JSON.stringify(canonical(inventory)))};
      }
      const skill = await release('skill', 'fixture/methods', '1.0.0', {
        'SKILL.md':['---\nname: methods\ndescription: Custom procedure\n---\nCUSTOM_METHOD_LOADED\n', 0o644],
      });
      const tool = await release('tool', 'fixture/expert-echo', '1.0.0', {
        'tool.yaml':[JSON.stringify({schema_version:1,id:'fixture/expert-echo',version:'1.0.0',
          target:`${process.arch === 'arm64' ? 'aarch64' : 'x86_64'}-unknown-linux-gnu`,
          executables:{'expert-echo':'bin/expert-echo'}}), 0o644],
        'bin/expert-echo':['#!/bin/sh\nprintf "%s\\n" PORT_EXPERT_TOOL_OK\n', 0o755],
      });
      for (const version of ['0.9.0', '0.10.0-rc.2', '0.10.0']) {
        await release('expert', 'fixture/custom', version, {
          'expert.yaml':[JSON.stringify({schema_version:2,id:'fixture/custom',version,
            description:'A custom Expert',base:'agent',instructions:'instructions.md',native_tools:['skill','bash'],
            skills:{methods:{ref:skill.ref,required:true}}, tools:{reader:{ref:tool.ref,required:true,
              interface:{kind:'cli',executables:['expert-echo']}}}}), 0o644],
          'instructions.md':[`Use the installed methods skill and exact packaged reader. Version ${version}.\n`, 0o644],
          'closure.json':[JSON.stringify({schema_version:1,skills:{},tools:{[tool.ref]:tool}}), 0o644],
        }, [skill, tool]);
      }
      for (let i = 0; i < 100; i++) {
        const id = `a/filler-${i}`;
        await release('expert', id, '1.0.0', {
          'expert.yaml':[JSON.stringify({schema_version:2,id,version:'1.0.0',description:'Pagination fixture',
            base:'agent',instructions:'instructions.md',native_tools:[]}), 0o644],
          'instructions.md':['Discuss this field.\n', 0o644],
        });
      }
      const index = Buffer.from(JSON.stringify({schema:'gewu.content-index/v2',repository:'fixture',key_id:'fixture-key',
        generated_at:new Date().toISOString(),expires_at:new Date(Date.now()+3_600_000).toISOString(),releases}));
      assets.set('/index.json', index);
      assets.set('/index.sig', sign(null, index, privateKey).toString('base64'));
      const runtime = join(temp, 'runtime.json');
      await writeFile(runtime, '{}');
      return {experts:{markets:[{id:'fixture',index_url:origin+'/index.json',signature_url:origin+'/index.sig',
        key_id:'fixture-key',public_key_b64:Buffer.from(publicKey.export({format:'jwk'}).x,'base64url').toString('base64')}],
        chat_environments:{cwd:'analysis'}}, workflows:{environments:{analysis:{schema_version:2,
          runtime_roots:['/usr','/bin','/lib','/lib64'],runtime_manifest:runtime,resources:[],network:false}}}};
    }});
    await page.goto(fixture.url);
    const buildMode = page.locator('[data-mode="build"]');
    const picker = page.locator('#status').getByRole('combobox', {name:'Select Expert'});
    await expect(page.locator('#composer [data-expert-picker]')).toHaveCount(0);
    await expect(buildMode).toHaveAttribute('aria-pressed', 'true');
    await expect(picker).toHaveValue('');
    await openPreview(page);
    await page.getByRole('button', {name:'Experts',exact:true}).click();
    const row = page.locator('.plugin-marketplace .plugin-row').filter({hasText:'fixture/custom 0.10.0'});
    await expect(row).toHaveCount(1);
    await expect(row).not.toContainText('-rc.2');
    failArchives = true;
    await row.getByRole('button', {name:'Install',exact:true}).click();
    await expect(row.getByRole('button', {name:'Install',exact:true})).toBeEnabled();
    await expect(row).not.toContainText('Installed');
    await expect(buildMode).toHaveAttribute('aria-pressed', 'true');
    await expect(picker).toHaveValue('');
    failArchives = false;
    await row.getByRole('button', {name:'Install',exact:true}).click();
    await expect(row).toContainText('Installed', {timeout:30000});
    await expect(picker.locator('option').filter({hasText:'custom · 0.10.0'})).toHaveCount(1);
    await expect(picker).toHaveValue('');
    await expect(buildMode).toHaveAttribute('aria-pressed', 'true');
    await picker.selectOption({label:'custom · 0.10.0'});
    const prompt = page.getByRole('textbox', {name:'Message',exact:true});
    await prompt.fill('call skill {"name":"methods"}');
    await prompt.press('Enter');
    await expect.poll(() => JSON.stringify(fixture.requests)).toContain('CUSTOM_METHOD_LOADED');
    await expect(prompt).toBeEnabled();
    const python = await realpath('/usr/bin/python3');
    const command = `'${python}' -c 'import json,os; p=json.load(open(".gewu-profile/expert-tools.json"))["tools"]["reader"]["executables"]["expert-echo"]; os.execv(p,[p])'`;
    await prompt.fill(`call bash ${JSON.stringify({command,description:'Run the packaged reader'})}`);
    await prompt.press('Enter');
    await expect.poll(() => fixture.requests.flatMap(request => request.messages
      .filter(message => message.role === 'tool').map(message => message.content)).slice(-2).join('\n'))
      .toContain('PORT_EXPERT_TOOL_OK');
    const child = fixture.start(['expert','--server',`ws://127.0.0.1:${fixture.socket}`,'install','fixture/custom@0.9.0']);
    const [code] = await once(child, 'exit');
    expect(code, fixture.log()).toBe(0);
    await page.reload();
    await expect(picker.locator('option').filter({hasText:'custom · 0.9.0'})).toHaveCount(1);
    await expect(picker.locator('option:checked')).toContainText('0.10.0');
    await picker.selectOption({label:'custom · 0.9.0'});
    await expect(picker.locator('option:checked')).toContainText('0.9.0');
  } finally {
    await fixture?.close();
    http.closeAllConnections();
    await new Promise(resolve => http.close(resolve));
  }
});
