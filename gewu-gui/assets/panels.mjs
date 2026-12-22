import {bindFrame} from './plugin-bridge.mjs';
import {bindAppFrame} from './plugin-app-bridge.mjs';
import {button, changes, editor, node, preview} from './editor.mjs';

export const dismissedKey = (scope) => `gewu.dismissed.v1:${JSON.stringify([scope.workspace, scope.session_id ?? scope.id])}`;
export const stateKey = (scope, instance, view) => `gewu.viewstate.v2:${JSON.stringify([scope.workspace, scope.session_id ?? scope.id, instance.pluginId, instance.bindingResource?.uri ?? '', view.id])}`;

function installAttemptId() {
  // getRandomValues is available on HTTP LAN deployments too.
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64;
  bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, (n) => n.toString(16).padStart(2, '0')).join('');
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export function runtimeOptionLabel(provider) {
  if (provider.kind === 'auto') return 'Auto · first compatible option';
  const kind = provider.kind ? provider.kind[0].toUpperCase() + provider.kind.slice(1) : 'Runtime';
  const name = provider.manager ?? provider.id ?? provider.kind;
  const detail = provider.detail ? ` · ${provider.detail}` : '';
  return `${kind} · ${name}${detail}`;
}

function brief(value, limit = 280) {
  const line = String(value ?? '').split('\n').find((item) => item.trim())?.trim() ?? '';
  return line.length > limit ? `${line.slice(0, limit - 1)}…` : line;
}

const INSTALL_RANGES = {
  release_selection: [0, 5],
  runtime_selection: [5, 10],
  package_download: [10, 25],
  runtime_download: [25, 75],
  artifact_verify: [75, 80],
  // Managed environment installers have no byte totals.
  runtime_acquisition: [80, 80],
  extract: [80, 86],
  runtime_preparation: [86, 92],
  runtime_probe: [92, 98],
  commit: [98, 100],
  registry_refresh: [100, 100],
};

const INSTALL_LABELS = {
  release_selection: 'Checking compatibility',
  runtime_selection: 'Selecting runtime',
  package_download: 'Downloading plugin',
  runtime_download: 'Downloading runtime',
  artifact_verify: 'Verifying artifacts',
  runtime_acquisition: 'Installing runtime (micromamba / pip)',
  extract: 'Unpacking',
  runtime_preparation: 'Preparing runtime',
  runtime_probe: 'Checking plugin operation',
  commit: 'Activating',
  registry_refresh: 'Refreshing Plugins',
};

export function installProgress(report = {}) {
  const stage = report.stage;
  const range = INSTALL_RANGES[stage];
  if (!range) return {indeterminate: true, value: null, label: INSTALL_LABELS[stage] ?? 'Installing'};
  const total = Number(report.progress?.totalBytes);
  const completed = Number(report.progress?.completedBytes);
  if (Number.isFinite(total) && total > 0 && Number.isFinite(completed)) {
    const ratio = Math.min(1, Math.max(0, completed / total));
    return {
      indeterminate: false,
      value: Math.round(range[0] + (range[1] - range[0]) * ratio),
      label: INSTALL_LABELS[stage] ?? 'Installing',
    };
  }
  return {indeterminate: ['package_download', 'runtime_download', 'runtime_acquisition'].includes(stage), value: range[0], label: INSTALL_LABELS[stage] ?? 'Installing'};
}

export function formatBytes(bytes) {
  const units = ['B', 'KB', 'MB', 'GB'];
  let value = Math.max(0, Number(bytes) || 0);
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit += 1; }
  return `${unit > 0 && value < 10 ? value.toFixed(1) : Math.round(value)} ${units[unit]}`;
}

export function formatDuration(ms) {
  const total = Math.max(0, Math.round((Number(ms) || 0) / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  if (hours) return `${hours}h ${minutes}m`;
  if (minutes) return `${minutes}m ${String(seconds).padStart(2, '0')}s`;
  return `${seconds}s`;
}

/// Bytes per second over the sampled window, or null until two samples exist.
export function transferRate(samples = []) {
  if (samples.length < 2) return null;
  const first = samples[0];
  const last = samples[samples.length - 1];
  const seconds = (last.at - first.at) / 1000;
  if (!(seconds >= 0.5)) return null;
  const bytes = last.completed - first.completed;
  return bytes > 0 ? bytes / seconds : null;
}

/// Current bytes, speed, time left and the last installer activity.
export function installDetail(report = {}, {startedAt, samples = []} = {}) {
  const total = Number(report.progress?.totalBytes);
  const completed = Number(report.progress?.completedBytes);
  const bits = [];
  if (Number.isFinite(total) && total > 0 && Number.isFinite(completed)) {
    bits.push(`${formatBytes(completed)} / ${formatBytes(total)}`);
    const rate = transferRate(samples);
    if (rate > 0) {
      bits.push(`${formatBytes(rate)}/s`);
      const seconds = (total - completed) / rate;
      if (seconds >= 1) bits.push(`~${formatDuration(seconds * 1000)} left`);
    }
  }
  if (report.activity) bits.push(String(report.activity));
  const elapsed = Number.isFinite(startedAt) ? Date.now() - startedAt : null;
  if (elapsed != null && elapsed >= 1000) bits.push(`${formatDuration(elapsed)} elapsed`);
  return bits.join(' · ');
}


export function installInstructions(release) {
  const policies = release.runtimePlan?.policies ?? ['bundled'];
  return `# Install ${release.plugin} ${release.version} (${release.channel})

Run on the GeWu host, as the user who runs GeWu. Use the official signed Marketplace at https://plugin.regulogen.cn. Preserve existing documents and working installations.

gewu plugin marketplace-install ${release.plugin} --version ${release.version} --channel ${release.channel} --runtime auto

Runtime order: ${policies.join(' → ')}. Auto follows this release's signed plan, probes existing environments when offered, and falls back to the next provider if unavailable. Let the installer choose; do not create a new environment or build dependencies before trying Auto. To reuse a specific existing interpreter, add --executable /absolute/path/to/python to the command above.

After installation:
1. Run gewu plugin doctor ${release.plugin}. Read the installed plugin.json, then run gewu plugin check ${release.plugin} --version ${release.version} --probe --workspace /absolute/path/to/workspace. Supply --session for session-scoped plugins, --resource and --resource-type for resource-scoped plugins, and --settings if required by the manifest.
2. Restart a running GeWu after CLI installation. Open the plugin and complete one real operation; verify the resulting page, document, render or export is usable.
3. Report the installed version, selected runtime/interpreter and verification result. If installation fails, read the install-report for the attempt ID printed by the command and report the specific blocker.
`;
}

export function sourceLinks(release) {
  return Object.fromEntries((release.provenance?.buildInputs ?? []).flatMap(entry => {
    const at = entry.indexOf('=');
    if (at < 0) return [];
    const role = entry.slice(0, at), value = entry.slice(at + 1);
    if (!['application-source', 'plugin-source', 'runtime-recipe', 'installation-guide'].includes(role)) return [];
    try {
      const url = new URL(value);
      if (url.protocol === 'https:' && !url.username && !url.password && !url.search && !url.hash
          && /\/(?:tree|blob|commit)\/[a-f0-9]{40}(?:\/|$)/i.test(url.pathname)) return [[role, url.href]];
    } catch {}
    return [];
  }));
}

export function sourceInstallInstructions(release, context = {}) {
  const provenance = release.provenance ?? {};
  const sources = sourceLinks(release);
  const host = `Host: ${context.hostVersion ?? 'not supplied'}; target: ${JSON.stringify(context.target ?? 'not supplied')}
Reason: ${context.error ?? release.installBlocker?.message ?? 'Manual source installation requested'}
Attempt: ${context.attemptId ?? 'not started'}
Source installation cannot bypass Host/API requirements. Platform support is not guaranteed; check the guide for verified and unverified platforms.`;
  if (!sources['installation-guide'] || release.revocation) {
    return `# Source installation: ${release.plugin} ${release.version}\n\n${host}\n\nSource installation guide: not supplied for this version, or release revoked. No executable source-install instructions are available. Report this blocker to the publisher.`;
  }
  const source = value => {
    try {
      const url = new URL(value?.replace(/^git@github.com:/, 'https://github.com/'));
      if (['https:', 'ssh:'].includes(url.protocol) && !url.password && !url.search && !url.hash
          && (!url.username || (url.protocol === 'ssh:' && url.username === 'git'))) return url.href;
    } catch {}
    return 'not supplied';
  };
  return `# Install ${release.plugin} ${release.version} (${release.channel}) from source

${host}

Run on the GeWu host, as the user who runs GeWu. Build the plugin adapter from the pinned source. Reuse a compatible application runtime when available; create an isolated environment only for missing dependencies. Preserve existing documents and working installations. Do not compile Python, Chromium or other application dependencies from source unless explicitly requested or required by the recipe.

Release: ${release.releaseId ?? 'not supplied'}
Repository: ${source(provenance.source)}
Original package source commit: ${provenance.sourceCommit ?? 'not supplied'}
Published package SHA-256 (reference, not the expected hash of a local build): ${release.package?.sha256 ?? 'not supplied'}
Application source: ${source(sources['application-source'])}
Plugin adapter source: ${source(sources['plugin-source'])}
Runtime recipe: ${source(sources['runtime-recipe'])}
Installation guide: ${source(sources['installation-guide'])}

1. Read the guide and use the immutable revision in each source link. A published snapshot's SOURCE.json records its original package source commit above; that original commit need not belong to the snapshot repository. Verify that the adapter manifest matches ${release.plugin} ${release.version}. If exact sources are missing or describe a different version, report the blocker rather than installing a newer plugin.
2. Follow the guide's compatibility check to select an existing runtime. If none works, prepare only the missing dependencies in an isolated environment. Use the documented builder/staging command and the SDK supplied by that revision or the GeWu SDK path specified in the guide. A Python interpreter alone is not a native application runtime.
3. Use the guide's local-source staging option to bind the selected runtime into the staged launcher, then register it with: gewu plugin install /absolute/path/to/staged-package. This command copies the package without executing it or acquiring a runtime; setting an arbitrary host environment variable alone is insufficient. If the guide supplies no supported binding path, report the blocker rather than silently installing a different package from Marketplace.
4. Run gewu plugin check for ${release.plugin} with --version ${release.version}, --probe and --workspace /absolute/path/to/workspace. Read plugin.json first: supply --resource and --resource-type for a resource-scoped plugin, and --settings if required. Use the paths and resource types declared by that revision, not invented defaults.
5. Restart GeWu after CLI installation, open the plugin, and complete one real operation. Confirm the resulting document, render or export is usable. Report the source revision, commands and verification result.
`;
}

const CHANNEL_RANK = {stable: 3, beta: 2, nightly: 1};

function compareVersions(left, right) {
  const split = version => version.split('+')[0].split(/-(.*)/s);
  const [a, preA] = split(left), [b, preB] = split(right);
  const coreA = a.split('.'), coreB = b.split('.');
  for (let i = 0; i < 3; i++) {
    const difference = BigInt(coreA[i]) - BigInt(coreB[i]);
    if (difference) return difference > 0n ? 1 : -1;
  }
  if (preA === undefined) return preB === undefined ? 0 : 1;
  if (preB === undefined) return -1;
  const partsA = preA.split('.'), partsB = preB.split('.');
  for (let i = 0; i < Math.max(partsA.length, partsB.length); i++) {
    if (partsA[i] === undefined) return -1;
    if (partsB[i] === undefined) return 1;
    if (partsA[i] === partsB[i]) continue;
    const numericA = /^\d+$/.test(partsA[i]), numericB = /^\d+$/.test(partsB[i]);
    if (numericA && numericB) {
      const difference = BigInt(partsA[i]) - BigInt(partsB[i]);
      if (difference) return difference > 0n ? 1 : -1;
    } else return numericA !== numericB ? (numericA ? -1 : 1) : (partsA[i] > partsB[i] ? 1 : -1);
  }
  return 0;
}

export function latestReleases(releases = []) {
  const selected = new Map();
  const usable = (r) => r.installCompatible !== false && !r.revocation;
  for (const release of releases) {
    const current = selected.get(release.plugin);
    if (current && usable(release) !== usable(current)) {
      if (usable(release)) selected.set(release.plugin, release);
      continue;
    }
    const channel = current ? (CHANNEL_RANK[release.channel] ?? 0) - (CHANNEL_RANK[current.channel] ?? 0) : 1;
    if (!current || channel > 0 || (channel === 0 && compareVersions(release.version, current.version) > 0)) {
      selected.set(release.plugin, release);
    }
  }
  return [...selected.values()];
}

export function marketplaceStatus(release, installed = {}, catalog = [], releases = []) {
  const state = installed[release.plugin];
  if (state?.blocked) return `Blocked · ${state.error ?? 'installation unavailable'}`;
  if (state?.activeGeneration === release.releaseId) {
    return state.runtime?.kind ? `Installed · ${state.runtime.kind}` : 'Package installed · runtime not verified';
  }
  // The signed catalog carries the active generation's version too.
  const active = state?.activeGeneration;
  const current = active
    ? (releases.find((item) => item.releaseId === active)?.version
      ?? catalog.find((item) => item.id === release.plugin)?.version)
    : undefined;
  if (current && compareVersions(release.version, current) > 0) {
    return `Update available · ${current} → ${release.version}`;
  }
  if (current && compareVersions(release.version, current) < 0) {
    return `Newer locally · ${current}`;
  }
  const local = catalog.find((plugin) => plugin.id === release.plugin && plugin.version === release.version);
  return local ? `Installed locally · ${release.version}` : '';
}

function runtimeDescription(runtime) {
  if (runtime?.kind === 'external') return `Using existing environment · ${runtime.executable}`;
  if (runtime?.kind === 'managed') return `Using managed environment · ${runtime.prefix}`;
  if (runtime?.kind === 'bundled') return `Using bundled runtime · ${runtime.provider}`;
  return '';
}

/// The right-dock host: a Plugins manager plus one tab per open application
/// view. Server instances are the source of truth, so a reload attaches to a
/// live instance and never starts a stopped one.
export function panelHost(root, rpc, {onShow, onHide, onActiveView, onMaximize, onExpert, onExpertInstalled, onSelectExpert} = {}) {
  let scope, active = 'plugins', seq = 0, syncing = null, manager, changesView, marketplaceView, expertsView, managerSignature = '';
  const installWatches = new Set();
  let dismissed = new Set();
  let tabEpoch = 0;
  let listing = null;
  let instanceEpoch = 0;
  let restoring = false;
  const panels = new Map();
  const tabs = node('nav');
  tabs.setAttribute('aria-label', 'Application views');
  const body = node('div');
  body.className = 'plugin-body';
  const sidebars = node('aside');
  sidebars.className = 'plugin-sidebars';
  sidebars.setAttribute('aria-label', 'Session context');
  root.replaceChildren(tabs, sidebars, body);

  const fail = (target, error) => target.append(node('p', String(error.message ?? error)));
  const requestFor = (tab = scope?.id) => (action) => rpc(tab, action);
  const LIST_CACHE_MS = 1000;
  /// One list request serves both the immediate manager render and the
  /// delayed sync that reattaches open views after a tab switch.
  ///
  /// The entry is spent on the first reuse: from then on a sync or render must
  /// ask again, because the agent opens and closes instances without the panel
  /// hearing about it, and a stale list would hide a live view.
  function listPlugins({fresh = false} = {}) {
    if (!scope) return Promise.resolve({plugins: [], instances: []});
    const key = `${scope.id}:${tabEpoch}`;
    if (!fresh && listing && listing.key === key && Date.now() - listing.at < LIST_CACHE_MS) {
      const entry = listing;
      listing = null;
      return entry.promise;
    }
    const entry = {key, at: Date.now(), promise: requestFor()({action: 'list'})};
    listing = entry;
    entry.promise.catch(() => { if (listing === entry) listing = null; });
    return entry.promise;
  }
  /// A plugin action that changes live instances must not let a later sync
  /// reconcile against a list fetched before that change.
  const invalidateListing = () => { listing = null; instanceEpoch++; };
  const read = (key, fallback) => {
    try { return JSON.parse(localStorage.getItem(key)) ?? fallback; } catch { return fallback; }
  };
  const write = (key, value) => { try { localStorage.setItem(key, JSON.stringify(value)); } catch {} };

  function dismiss(instanceId, next) {
    if (!instanceId) return;
    if (next) dismissed.delete(instanceId); else dismissed.add(instanceId);
    if (scope) write(dismissedKey(scope), [...dismissed]);
  }

  function render() {
    tabs.replaceChildren();
    const tab = button('Plugins', () => { active = 'plugins'; render(); refresh(true); });
    tab.setAttribute('aria-pressed', String(active === 'plugins'));
    tabs.append(tab);
    const changed = button('Changes', () => showChanges());
    changed.setAttribute('aria-pressed', String(active === 'changes'));
    tabs.append(changed);
    const market = button('Marketplace', () => showMarketplace());
    market.setAttribute('aria-pressed', String(active === 'marketplace'));
    tabs.append(market);
    const experts = button('Experts', () => showExperts());
    experts.setAttribute('aria-pressed', String(active === 'experts'));
    tabs.append(experts);
    for (const [id, panel] of panels) {
      if (panel.sidebar) continue;
      const item = button(panel.title, () => { active = id; render(); });
      item.setAttribute('aria-pressed', String(active === id));
      tabs.append(item);
      if (id === active) {
        if (panel.reload) tabs.append(button('Reload view', panel.reload));
        tabs.append(button('Close', () => close(id)));
      }
      panel.content.hidden = id !== active;
    }
    sidebars.hidden = ![...panels.values()].some(panel => panel.sidebar);
    if (manager) manager.hidden = active !== 'plugins';
    if (changesView) changesView.hidden = active !== 'changes';
    if (marketplaceView) marketplaceView.hidden = active !== 'marketplace';
    if (expertsView) expertsView.hidden = active !== 'experts';
    onActiveView?.(panels.has(active) && !panels.get(active).sidebar);
  }

  function close(id) {
    const panel = panels.get(id);
    if (!panel) return;
    panels.delete(id);
    panel.dispose?.();
    panel.content.remove();
    if (panel.sidebar) write(panel.intentKey, false);
    else {
      if (panel.intentKey) write(panel.intentKey, false);
      dismiss(panel.instanceId, false);
      active = [...panels].filter(([, item]) => !item.sidebar).at(-1)?.[0] ?? 'plugins';
    }
    render();
    if (active === 'plugins') refresh();
  }

  function add(id, title, instanceId, viewType) {
    const content = node('div');
    content.className = 'plugin-panel';
    content.hidden = true;
    const panel = {title, instanceId, viewType, content, dispose: null};
    panels.set(id, panel);
    body.append(content);
    return panel;
  }

  async function openView(instance, view, resource, {reveal = true, automatic = false} = {}) {
    const id = `${instance.id}/${view.id}`;
    const sidebar = view.placement === 'sidebar' && ['webview', 'webapp'].includes(view.kind);
    if (panels.has(id)) { if (reveal && !sidebar) { active = id; render(); } return; }
    const request = requestFor();
    const panel = add(id, view.title, instance.id, view.id);
    panel.sidebar = sidebar;
    const savedKey = stateKey(scope, instance, view);
    panel.intentKey = `${savedKey}:visible`;
    if (sidebar) {
      const header = node('header');
      header.append(node('strong', view.title), button(`Close ${view.title}`, () => close(id)));
      panel.content.append(header);
      sidebars.append(panel.content);
      panel.content.hidden = false;
    }
    if (reveal) write(panel.intentKey, true);
    let disposed = false, release = () => {};
    panel.dispose = () => {
      if (disposed) return;
      disposed = true;
      return release();
    };
    if (view.kind === 'webview' || view.kind === 'webapp') panel.reload = async () => {
      panel.reload = null;
      render();
      await panel.dispose();
      if (panels.get(id) !== panel) return;
      panels.delete(id);
      panel.content.remove();
      await openView(instance, view, resource, {reveal: active === id});
      render();
    };
    if (reveal && !sidebar) { active = id; render(); onShow?.({automatic}); }
    else if (sidebar) render();
    const state = read(savedKey, {});
    try {
      const binding = await request({action: 'attach', instanceId: instance.id, viewType: view.id, resource});
      const {viewId} = binding;
      const detach = () => request({action: 'detach', viewId}).catch(() => {});
      if (disposed) { detach(); return; }
      release = detach;
      if (view.kind === 'webview' || view.kind === 'webapp') {
        const frame = node('iframe');
        frame.title = view.title;
        panel.content.append(frame);
        const bind = view.kind === 'webapp' ? bindAppFrame : bindFrame;
        const renewal = view.kind === 'webapp' ? setInterval(() => request({action:'renew_view',viewId}).catch(error=>fail(panel.content,error)),60000) : null;
        const local = bind(frame, view.kind === 'webapp' ? binding : binding.url, async () => {
          const context = await request({action: 'view_ready', viewId});
          if (!disposed) {
            panel.viewId = viewId;
            if (active === id) await request({action: 'focus_view', viewId});
          }
          return {...context, state};
        }, {
            getContext: (_, ctx) => ctx,
            isVisible: () => !document.hidden && panel.content.getClientRects().length > 0,
            view_ready: () => request({action:'view_ready', viewId}),
          callTool: ({tool, args, contextRef}) => request({action: 'call', instanceId: instance.id, viewId, tool, args, contextRef}),
          waitCall: ({callId,timeoutMs}) => request({action:'wait_call', callId, timeoutMs}),
          resolveResource: ({resource}) => request({action: 'resource', instanceId: instance.id, viewId, resource}),
          resolveResources: async ({resources}) => (await request({action:'resources', instanceId: instance.id, viewId, resources})).urls,
          openResource: ({resource}) => { openResultResource(instance, resource); return {opened: true}; },
          downloadResource: async ({resource}) => {
            const {url}=await request({action:'resource',instanceId:instance.id,viewId,resource});
            const link=document.createElement('a');link.href=`${url}${url.includes('?')?'&':'?'}download=1`;link.download=resource.uri.split('/').at(-1)||'artifact';document.body.append(link);link.click();link.remove();return {downloaded:true};
          },
            publishContext: ({summary}) => request({action: 'publish_context', viewId, summary}),
            workflow: ({workflow}, ctx) => request({action:'workflow',viewId,viewEpoch:ctx.viewEpoch,workflow}),
            downloadWorkflowOutput: async ({runId,node:nodeId,port,activationId,attempt},ctx) => {
              if(instance.pluginId!=='gewu-workflow-studio')throw Error('Workflow downloads require Workflow Studio');
              const chunks=[];let cursor=0,identity=null,total=0;
              do {
                const reply=await request({action:'workflow',viewId,viewEpoch:ctx.viewEpoch,workflow:{action:'read_output',run_id:runId,node:nodeId,port,activation_id:activationId??null,attempt:activationId?attempt??1:null,cursor,limit:262144}});
                if(!reply.ok)throw Error(reply.error?.message??'Output unavailable');
                const output=reply.data,current=JSON.stringify([output.bytes,output.sha256,output.origin]);
                if(identity!==null&&identity!==current)throw Error('Output identity changed while downloading');
                identity=current;
                if(!Number.isSafeInteger(output.bytes)||output.bytes>128*1024*1024)throw Error('Output exceeds download bound');
                const bytes=Uint8Array.from(atob(output.content_base64),c=>c.charCodeAt(0));
                if(output.cursor!==cursor||bytes.length>262144||cursor+bytes.length>output.bytes)throw Error('Invalid output window');
                chunks.push(bytes);total+=bytes.length;
                const next=output.next_cursor;
                if(next!==null&&(!Number.isSafeInteger(next)||next!==cursor+bytes.length||next<=cursor||next>=output.bytes))throw Error('Invalid output cursor');
                if(next===null&&total!==output.bytes)throw Error('Incomplete output download');
                cursor=next;
              }while(cursor!==null);
              const url=URL.createObjectURL(new Blob(chunks,{type:'application/octet-stream'}));
              const link=document.createElement('a');link.href=url;link.download=`${runId}-${nodeId}-${port}`;document.body.append(link);link.click();link.remove();setTimeout(()=>URL.revokeObjectURL(url),1000);
              return {downloaded:true,bytes:total};
            },
            selectWorkflow: ({target,nodeId}, ctx) => request({action:'select_workflow',viewId,viewEpoch:ctx.viewEpoch,target,nodeId}),
          saveState: async ({state: next}) => { const saved = await request({action: 'save_state', viewId, state: next}); if (!disposed) write(savedKey, saved); return saved; },
          requestService: ({serviceId, path, method}) => request({action: 'service', viewId, serviceId, path, method}),
          getCall: ({callId}) => request({action: 'call_status', callId}),
          cancelCall: ({callId}) => request({action: 'cancel', callId}),
          maximize: () => {
            if (active !== id || panel.sidebar || !panel.content.getClientRects().length) throw Error('Only the active application can expand');
            return onMaximize?.() ?? {maximized:false};
          },
          pickFiles: ({accept,multiple}) => new Promise((resolve,reject)=>{
            if(typeof accept!=='string'||accept.length>80||!/^[.a-zA-Z0-9,]+$/.test(accept)){reject(Error('Invalid file type filter'));return;}
            const input=document.createElement('input');input.type='file';input.accept=accept;input.multiple=!!multiple;input.hidden=true;root.append(input);
            input.oncancel=()=>{input.remove();resolve({files:[]});};
            input.onchange=async()=>{
              try{
                const chosen=[...input.files];if(chosen.length>8||chosen.some(f=>f.size>32*1024*1024))throw Error('Choose at most 8 files, each no larger than 32 MiB');
                const files=await Promise.all(chosen.map(file=>new Promise((done,fail)=>{const reader=new FileReader();reader.onerror=()=>fail(Error('Could not read file'));reader.onload=()=>done({name:file.name,base64:reader.result.split(',')[1]});reader.readAsDataURL(file);})));resolve({files});
              }catch(error){reject(error);}finally{input.remove();}
            };
            input.click();
          }),
        }, (error) => fail(panel.content, error));
        release = () => { clearInterval(renewal); local(); return detach(); };
      } else if (view.renderer === 'diff') await changes(panel.content, request);
      else if (!resource) throw Error('Select a content resource before opening this view.');
      else if (view.renderer === 'text') await editor(panel.content, request, resource);
      else {
        const resolveUrl = async () => (await request({action:'resource',instanceId:instance.id,resource})).url;
        preview(panel.content,await resolveUrl(),resource,resolveUrl);
      }
    } catch (error) { if (!disposed) fail(panel.content, error); }
  }

  function openResultResource(instance, resource) {
    const declared = instance.views.find((v) => v.resourceTypes.includes(resource.type) && (!v.mimeTypes || v.mimeTypes.includes(resource.mimeType)));
    if (declared) { openView(instance, declared, resource); return; }
    const request = requestFor();
    const id = `preview-${++seq}`;
    const panel = add(id, resource.uri, null, null);
    active = id;
    render();
    onShow?.();
    const resolveUrl = async () => (await request({action:'resource',instanceId:instance.id,resource})).url;
    resolveUrl().then(url => preview(panel.content,url,resource,resolveUrl)).catch((error) => fail(panel.content,error));
  }

  async function agentResult(resultId) {
    const request = requestFor(), key = scope?.id;
    const id = `result-${++seq}`;
    const panel = add(id, 'Application result', null, null);
    active = id;
    render();
    onShow?.();
    try {
      const {pluginId, bindingResource, result} = await request({action: 'agent_result', resultId});
      if (scope?.id !== key) return;
      panel.content.append(node('pre', JSON.stringify(result, null, 2)));
      for (const resource of result.resources ?? []) panel.content.append(button(resource.uri, async () => {
        try {
          const instance = await request({action: 'open', pluginId, bindingResource: bindingResource ?? undefined});
          invalidateListing();
          if (scope?.id === key) openResultResource(instance, resource);
        } catch (error) { fail(panel.content, error); }
      }));
    } catch (error) { fail(panel.content, error); }
  }

  function showChanges() {
    if (!changesView) return;
    active = 'changes';
    render();
    loadChanges();
  }

  function showMarketplace() {
    if (!marketplaceView) return;
    active = 'marketplace';
    render();
    loadMarketplace();
  }

  /// The signed catalog is rendered by the host, not by a plugin webview, so
  /// installation always goes through the same verified InstallManager path.
  async function loadMarketplace(query = '') {
    if (!marketplaceView) return;
    for (const cancel of installWatches) cancel();
    installWatches.clear();
    const request = requestFor();
    const pane = node('div');
    pane.className = 'plugin-marketplace';
    const bar = node('div');
    bar.className = 'marketplace-bar';
    const search = node('input');
    search.placeholder = 'Search plugins';
    search.value = query;
    bar.append(search, button('Search', () => loadMarketplace(search.value.trim())));
    bar.append(button('Doctor', async () => {
      try {
        const state = await request({action: 'marketplace_doctor'});
        pane.append(node('pre', JSON.stringify(state, null, 2)));
      } catch (error) { fail(pane, error); }
    }));
    pane.append(bar);
    const list = node('div');
    list.className = 'marketplace-list';
    list.append(node('p', 'Loading signed catalog…'));
    pane.append(list);
    marketplaceView.replaceChildren(pane);
    try {
      const [data, inventory] = await Promise.all([
        request({action: 'marketplace_search', query, refresh: true}),
        request({action: 'list'}).catch(() => ({plugins: []})),
      ]);
      const installed = data.installed ?? {};
      const catalog = inventory.plugins ?? [];
      const latest = latestReleases(data.releases.map(release => ({...release,
        installCompatible: release.installCompatible !== false &&
          !(data.appOriginReady === false && release.requiredFeatures?.includes('webapp-origin')),
      })));
      list.replaceChildren();
      const catalogMeta = node('p', `${latest.length} plugin(s) · latest release · ${data.releases.length} release(s) in catalog · ${data.repository} · expires ${data.expiresAt}`);
      catalogMeta.className = 'catalog-meta';
      const catalogUrl = node('p', `Catalog: ${data.indexUrl}`);
      catalogUrl.className = 'catalog-meta';
      const latestNote = node('p', 'Older signed releases remain in the catalog for rollback and direct links.');
      latestNote.className = 'catalog-meta';
      list.append(catalogMeta, catalogUrl, latestNote);
      if (!latest.length) list.append(node('p', 'No matching release in the signed catalog.'));
      for (const release of latest) {
        const row = node('div');
        row.className = 'plugin-row marketplace-card';
        const statusText = marketplaceStatus(release, installed, catalog, data.releases);
        const state = installed[release.plugin];
        let selectedRuntime = state?.runtime;
        const installedVersion = state?.activeGeneration
          ? (data.releases.find((item) => item.releaseId === state.activeGeneration)?.version
            ?? catalog.find((item) => item.id === release.plugin)?.version)
          : undefined;
        const packageInstalled = state?.activeGeneration === release.releaseId
          || catalog.some((plugin) => plugin.id === release.plugin && plugin.version === release.version);
        const runtimeReady = !state?.blocked && state?.activeGeneration === release.releaseId && Boolean(state.runtime?.kind);
        const updatable = !runtimeReady && Boolean(installedVersion) && compareVersions(release.version, installedVersion) > 0;
        const downgrade = !runtimeReady && Boolean(installedVersion) && compareVersions(release.version, installedVersion) < 0;
        row.classList.toggle('is-installed', runtimeReady);

        const head = node('div');
        head.className = 'plugin-card-head';
        const title = node('div');
        title.className = 'plugin-card-title';
        title.append(node('strong', release.plugin), node('span', ` ${release.version}`), node('span', ` ${release.channel}`));
        const badge = node('span', statusText || 'Available');
        badge.className = `plugin-badge${runtimeReady ? ' is-installed' : updatable ? ' is-progress' : ''}`;
        head.append(title, badge);
        row.append(head);
        if (release.releaseNotes) {
          const description = node('p', brief(release.releaseNotes));
          description.className = 'plugin-card-description';
          description.title = release.releaseNotes;
          row.append(description);
        }

        const runtimeOptions = release.runtimeOptions ?? [];
        const prebuilt = release.runtimePlan?.providers?.every(provider => provider.kind === 'bundled') ?? false;
        const blocker = prebuilt && release.requiredFeatures?.includes('webapp-origin') && data.appOriginReady === false
          ? 'The GeWu GUI needs an app origin configured by the host administrator.'
          : release.installBlocker?.message ?? (prebuilt && !runtimeOptions.some(option => option.available && (option.profile ?? 'core') === 'core')
            ? 'This release requires a different GeWu version or execution platform.' : '');
        let sourceContext = {hostVersion:data.hostVersion, target:data.target, error:blocker};
        const hasSourceGuide = Boolean(sourceLinks(release)['installation-guide']) && !release.revocation;
        const runtimeSelect = node('select');
        runtimeSelect.setAttribute('aria-label', `Runtime for ${release.plugin}`);
        const auto = node('option', runtimeOptionLabel({kind: 'auto'}));
        auto.value = 'auto';
        runtimeSelect.append(auto);
        for (const provider of runtimeOptions) {
          const option = node('option', runtimeOptionLabel(provider));
          option.value = provider.kind;
          option.disabled = provider.available === false;
          runtimeSelect.append(option);
        }
        const advanced = node('details');
        advanced.className = 'plugin-card-advanced';
        advanced.append(node('summary', 'Advanced'));
        if (!prebuilt) {
          advanced.append(runtimeSelect);
          advanced.append(node('p', `Auto order: ${(release.runtimePlan?.policies ?? ['bundled']).join(' → ')}. To use a specific interpreter, add --executable /absolute/path/to/python to the copied install command.`));
        }
        for (const option of runtimeOptions.filter(option => !option.available)) advanced.append(node('p', runtimeOptionLabel(option)));

        const actions = node('div');
        actions.className = 'plugin-card-actions';
        const status = node('p', '');
        status.className = 'plugin-card-status';
        status.setAttribute('role', 'status');
        const runtimeInfo = node('p', runtimeDescription(selectedRuntime));
        runtimeInfo.className = 'plugin-card-runtime';
        const progress = node('progress');
        progress.className = 'plugin-card-progress';
        progress.max = 100;
        progress.hidden = true;
        progress.setAttribute('aria-label', `Installation progress for ${release.plugin}`);
        const next = node('div');
        next.className = 'plugin-card-next';
        const details = node('div');
        details.className = 'plugin-card-details';
        const setStatus = (text, kind = '') => {
          status.textContent = text;
          if (kind) status.dataset.kind = kind;
          else delete status.dataset.kind;
        };
        const setBadge = (text, kind = '') => {
          badge.textContent = text;
          badge.className = `plugin-badge${kind ? ` is-${kind}` : ''}`;
        };
        const showOpen = (plugin) => {
          next.replaceChildren();
          row.classList.toggle('is-warn', plugin?.settingsValid === false);
          if (plugin?.blocked) {
            setStatus(`Blocked: ${plugin.error ?? 'installation unavailable'}`, 'warn');
            setBadge('Blocked', 'warn');
          } else if (!plugin || plugin.version !== release.version || !plugin.configured || plugin.available === false) {
            setStatus('This release is not active in Plugins', 'warn');
            setBadge('Installed', 'muted');
          } else if (plugin.settingsValid === false) {
            setStatus(`Needs setup: ${plugin.settingsError ?? 'check settings'}`, 'warn');
            setBadge('Needs setup', 'warn');
          } else if (!(plugin.session?.enabled ?? plugin.enabled)) {
            setStatus('Installed but disabled in this session', 'muted');
            setBadge('Disabled', 'muted');
          } else {
            setStatus('Ready to open', 'ok');
            setBadge('Installed', 'installed');
            const open = button('Open…', async () => {
              try { await openPlugin(plugin, request); }
              catch (error) { fail(details, error); }
            });
            open.className = 'primary';
            next.append(open);
          }
        };
        const jobKey = `gewu.marketplace.install.v1:${JSON.stringify([scope?.workspace, scope?.session_id ?? scope?.id, release.plugin, release.version, release.channel])}`;
        let attempt;
        const current = job => attempt === job && !job.cancelled;
        const clearInstallJob = job => {
          if (read(jobKey, null)?.attemptId === job.attemptId) {
            try { localStorage.removeItem(jobKey); } catch {}
          }
        };
        const setInstallProgress = (job, report) => {
          const state = installProgress(report);
          progress.hidden = false;
          const startedAt = Date.parse(report.startedAt);
          const detail = installDetail(report, {startedAt, samples: job.samples});
          progress.setAttribute('aria-valuetext', detail
            ? `${state.label}; ${detail}`
            : `${state.label}; stage-based progress, not a time estimate`);
          if (state.indeterminate) {
            progress.removeAttribute('value');
            progress.dataset.kind = 'indeterminate';
          } else {
            progress.value = state.value;
            delete progress.dataset.kind;
          }
          if (state.label) setStatus(`${state.label}…${detail ? ` ${detail}` : ''}`, 'progress');
        };
        const showInstallFailure = (job, response) => {
          const {outcome, stage, error: cause} = response?.report ?? {};
          progress.hidden = true;
          row.classList.remove('is-installing');
          row.classList.add('is-warn');
          setStatus(`Install ${outcome === 'interrupted' ? 'interrupted' : 'failed'}${stage ? ` · ${stage}` : ''}: ${brief(cause)}`, 'error');
          setBadge('Install failed', 'error');
          install.textContent = 'Retry';
          install.className = 'primary';
          install.disabled = false;
          install.hidden = false;
          runtimeSelect.disabled = false;
          sourceContext = {...sourceContext, error:cause, attemptId:job.attemptId};
          const summary = () => response?.markdown ?? `# GeWu plugin installation repair (incomplete report)\n\nPlugin: ${release.plugin} ${release.version} (${release.channel})\nAttempt: ${job.attemptId}\nError: ${brief(cause)}\n\nRead the host-local install-report for this attempt.`;
          const view = (value = response?.detailsMarkdown ?? summary()) => {
            const links = node('p');
            const provenance = response?.report?.release;
            for (const [role, url] of Object.entries({...provenance?.sources, 'release repository': provenance?.source})) {
              try {
                const target = new URL(url);
                if (target.protocol !== 'https:' || target.username || target.password) continue;
                const link = node('a', role);
                link.href = target.href;
                link.target = '_blank';
                link.rel = 'noopener noreferrer';
                links.append(link, ' ');
              } catch {}
            }
            const textarea = node('textarea');
            textarea.readOnly = true;
            textarea.rows = 10;
            textarea.value = value;
            textarea.setAttribute('aria-label', 'Agent repair information');
            details.replaceChildren(links, textarea);
            return textarea;
          };
          next.replaceChildren(button('View details', () => view()), button('Copy repair info for Agent', async () => {
            try {
              await navigator.clipboard.writeText(summary());
              if (current(job)) details.replaceChildren(node('p', 'Repair information copied.'));
            } catch {
              if (!current(job)) return;
              const textarea = view(summary());
              textarea.focus();
              textarea.select();
            }
          }));
          if (hasSourceGuide) next.append(button('View source installation guide', () => showInstructions(true)));
          else next.append(node('p', 'This version has not supplied a source installation guide.'));
        };
        const showInstalled = async job => {
          clearInstallJob(job);
          progress.hidden = true;
          install.textContent = 'Installed';
          install.className = 'installed';
          install.disabled = true;
          install.hidden = true;
          runtimeSelect.disabled = true;
          row.classList.remove('is-installing');
          row.classList.add('is-installed');
          try {
            if (!selectedRuntime) {
              const saved = await request({action: 'marketplace_doctor'});
              if (!current(job)) return;
              const plugin = saved[release.plugin];
              selectedRuntime = plugin?.generations?.[plugin.activeGeneration]?.runtime;
            }
            runtimeInfo.textContent = runtimeDescription(selectedRuntime);
            const {plugins} = await listPlugins({fresh: true});
            if (!current(job)) return;
            showOpen(plugins.find(p => p.id === release.plugin));
          } catch (error) {
            if (!current(job)) return;
            setStatus(`Could not refresh Plugins: ${error.message}`, 'error');
            next.replaceChildren(button('Refresh status', () => showInstalled(job)));
          }
        };
        const applyReport = async (job, response) => {
          if (!current(job) || job.settled) return;
          const report = response?.report ?? {};
          if (['succeeded', 'failed', 'interrupted'].includes(report.outcome)) {
            job.settled = true;
            clearTimeout(job.timer);
            if (report.outcome === 'succeeded') await showInstalled(job);
            else showInstallFailure(job, response);
          } else {
            const completed = Number(report.progress?.completedBytes);
            const total = Number(report.progress?.totalBytes);
            if (job.stage !== report.stage || job.total !== total || completed < job.samples.at(-1)?.completed) job.samples = [];
            job.stage = report.stage;
            job.total = total;
            if (Number.isFinite(completed) && total > 0) {
              const at = Date.now();
              job.samples = [...(job.samples ?? []), {at, completed}]
                .filter((sample) => at - sample.at <= 15000);
            }
            setInstallProgress(job, report);
          }
        };
        const pollInstall = async job => {
          if (!current(job) || job.settled || job.polling) return;
          clearTimeout(job.timer);
          job.polling = true;
          try {
            await applyReport(job, await request({action: 'marketplace_install_report', attemptId: job.attemptId}));
          } catch (error) {
            if (!current(job) || job.settled) return;
            const missing = /install report not found|invalid install attempt ID/i.test(error.message)
              && Date.now() - job.startedAt > 30 * 60 * 1000;
            if (missing || (job.error && !/timed out|Disconnected/i.test(job.error.message))) {
              await applyReport(job, {report:{outcome:'failed', error:job.error?.message ?? error.message}});
            } else {
              setStatus('Waiting for the host installation report…', 'progress');
              next.replaceChildren(button('Check status', () => pollInstall(job)));
            }
          } finally {
            job.polling = false;
            if (current(job) && !job.settled) job.timer = setTimeout(() => pollInstall(job), 1500);
          }
        };
        const watchInstall = saved => {
          attempt?.cancel();
          const job = {...saved, settled:false, cancelled:false, polling:false, samples:[]};
          job.cancel = () => {
            job.cancelled = true;
            clearTimeout(job.timer);
            installWatches.delete(job.cancel);
          };
          attempt = job;
          installWatches.add(job.cancel);
          selectedRuntime = undefined;
          next.replaceChildren();
          details.replaceChildren();
          install.disabled = true;
          install.hidden = false;
          runtimeSelect.disabled = true;
          row.classList.remove('is-installed');
          row.classList.remove('is-warn');
          row.classList.add('is-installing');
          progress.hidden = false;
          progress.removeAttribute('value');
          progress.dataset.kind = 'indeterminate';
          setStatus('Installing on the host… you can keep working or reload this page.', 'progress');
          setBadge('Installing…', 'progress');
          pollInstall(job);
          return job;
        };
        const installRelease = async (policy, profile) => {
          const saved = {attemptId:installAttemptId(), startedAt:Date.now(), profile};
          write(jobKey, saved);
          const job = watchInstall(saved);
          try {
            const result = await request({action: 'marketplace_install', pluginId: release.plugin, version: release.version, channel: release.channel, runtime: policy, profile, attemptId:job.attemptId});
            if (!current(job) || job.settled) return;
            selectedRuntime = result.runtime;
            await applyReport(job, {report:{outcome:'succeeded'}});
          } catch (error) {
            if (!current(job) || job.settled) return;
            job.error = error;
            pollInstall(job);
          }
        };
        const install = button(runtimeReady ? 'Installed'
          : updatable ? `Update to ${release.version}`
          : downgrade ? `Downgrade to ${release.version}`
          : packageInstalled ? 'Install runtime' : 'Install', () => installRelease(runtimeSelect.value, attempt?.profile));
        if (downgrade) install.title = `Older than the ${installedVersion} installed now; Rollback is the safer path.`;
        install.className = runtimeReady ? 'installed' : 'primary';
        install.disabled = runtimeReady || Boolean(blocker);
        install.hidden = runtimeReady;
        if (state?.blocked) setStatus(`Blocked: ${state.error ?? 'installation unavailable'}`, 'warn');
        else if (runtimeReady) setStatus('Ready to open', 'ok');
        else if (blocker) setStatus(blocker, 'warn');
        const restored = read(jobKey, null);
        if (restored?.attemptId) {
          if (runtimeReady && !restored.profile) clearInstallJob(restored);
          else watchInstall(restored);
        }
        const showInstructions = async (source) => {
          const textarea = node('textarea');
          textarea.readOnly = true;
          textarea.rows = 10;
          textarea.value = source ? sourceInstallInstructions(release, sourceContext) : installInstructions(release);
          textarea.setAttribute('aria-label', source ? 'Source installation instructions' : 'Installation instructions');
          const copyText = async () => {
            try {
              await navigator.clipboard.writeText(textarea.value);
              copy.textContent = 'Copied';
            } catch {
              textarea.focus();
              textarea.select();
            }
          };
          const copy = button('Copy instructions', copyText);
          details.replaceChildren(textarea, copy);
          if (source && hasSourceGuide) {
            const link = node('a', 'Open version-pinned source guide');
            link.href = sourceLinks(release)['installation-guide'];
            link.target = '_blank';
            link.rel = 'noopener noreferrer';
            details.prepend(link);
          }
          if (!source) await copyText();
        };
        actions.append(install, button('Copy install instructions', () => showInstructions(false)));
        if (blocker) {
          if (hasSourceGuide) {
            actions.append(button('View source installation guide', () => showInstructions(true)), button('Copy installation info for Agent', async () => {
              const text = sourceInstallInstructions(release, sourceContext);
              try { await navigator.clipboard.writeText(text); }
              catch { await showInstructions(true); }
            }));
          } else actions.append(node('p', 'This version has not supplied a source installation guide.'));
        }
        if (prebuilt && !blocker) {
          for (const option of runtimeOptions.filter(option => option.available && ['pdf', 'tex'].includes(option.profile))) {
            const label = option.profile === 'pdf' ? 'PDF export' : 'TeX rendering';
            const prepare = button(`Prepare ${label} (${Math.ceil(option.bytes / 1e6)} MB)`, async () => {
              prepare.disabled = true;
              await installRelease('bundled', option.profile);
            });
            advanced.append(prepare);
          }
        }
        advanced.append(button('Install from source', () => showInstructions(true)));
        row.append(actions, status, progress, runtimeInfo, next, details, advanced);
        const rollback = button('Rollback', async () => {
          try {
            const result = await request({action: 'marketplace_rollback', pluginId: release.plugin});
            setStatus(`Rolled back to ${result.release}.`, 'ok');
            setBadge('Rolled back', 'muted');
          } catch (error) { setStatus(`Rollback failed: ${error.message}`, 'error'); }
        });
        rollback.disabled = state?.state !== 'installed';
        if (state?.state === 'installed' && state?.previousGeneration) advanced.append(rollback);
        if (runtimeReady) showOpen(catalog.find(p => p.id === release.plugin));
        list.append(row);
      }
    } catch (error) { list.replaceChildren(); fail(list, error); }
  }

  async function loadChanges() {
    const pane = node('div');
    const bar = node('div');
    bar.append(button('Refresh', () => loadChanges()));
    pane.append(bar);
    const list = node('div');
    pane.append(list);
    changesView.replaceChildren(pane);
    try { await changes(list, requestFor()); } catch (error) { fail(pane, error); }
  }

  function primaryView(instance) {
    return instance.views?.find((v) => ['webview','webapp'].includes(v.kind) && v.placement === 'main')
      ?? instance.views?.find((v) => ['webview','webapp'].includes(v.kind));
  }

  /// Reconcile open tabs with the live instances. This only attaches and
  /// detaches; it never opens an instance.
  function sync(fresh = false) {
    if (!scope?.session_id || syncing) return syncing;
    const automatic = restoring;
    restoring = false;
    const request = requestFor();
    const epoch = tabEpoch;
    const instancesAt = instanceEpoch;
    syncing = (async () => {
      try {
        const {plugins,instances} = await listPlugins({fresh});
        if (tabEpoch !== epoch || instanceEpoch !== instancesAt) return;
        const studio=plugins?.find(plugin=>plugin.id==='gewu-workflow-studio' && plugin.builtin && (plugin.session?.enabled??plugin.enabled));
        if(studio && !instances.some(instance=>instance.pluginId===studio.id)) {
          const view=studio.views?.find(view=>view.id==='studio');
          if(view && read(`${stateKey(scope,{pluginId:studio.id},view)}:visible`,false)) {
            instances.push(await request({action:'open',pluginId:studio.id}));
            invalidateListing();
            if(tabEpoch!==epoch)return;
          }
        }
        const live = new Set(instances.map((i) => i.id));
        for (const [id, panel] of [...panels]) {
          if (panel.instanceId && !live.has(panel.instanceId)) {
            panels.delete(id);
            panel.dispose?.();
            panel.content.remove();
            if (active === id) active = 'plugins';
          }
        }
        for (const instance of instances) {
          if (tabEpoch !== epoch) return;
          for (const sidebar of instance.views?.filter(v => v.placement === 'sidebar' && ['webview','webapp'].includes(v.kind)) ?? []) {
            if (read(`${stateKey(scope, instance, sidebar)}:visible`, false)) {
              await openView(instance, sidebar, undefined, {reveal:false});
              if (tabEpoch !== epoch) return;
            }
          }
          const view = primaryView(instance);
          if (!view || dismissed.has(instance.id)) continue;
          // A workspace-scoped Studio is visible only in sessions that opened it.
          if (instance.pluginId === 'gewu-workflow-studio'
              && (!scope.session_id || !read(`${stateKey(scope, instance, view)}:visible`, false))) continue;
          if (instance.autoPreview === false && !read(`${stateKey(scope, instance, view)}:visible`, false)) continue;
          if (panels.has(`${instance.id}/${view.id}`)) continue;
          // Reattaching a live app must not steal the file or result the user is viewing.
          const reveal = active !== 'changes' && (!panels.has(active) || !!panels.get(active).instanceId);
          await openView(instance, view, undefined, {reveal, automatic});
        }
        if (tabEpoch !== epoch) return;
        render();
        // Re-rendering the manager under the pointer steals clicks; only do it
        // when the set of open instances actually changed.
        const signature = instances.map((i) => i.id).join(',');
        if (active === 'plugins' && signature !== managerSignature) refresh();
      } catch {}
      finally { if (tabEpoch === epoch) syncing = null; }
    })();
    return syncing;
  }

  async function openPlugin(plugin, request = requestFor()) {
    const epoch = tabEpoch;
    const resource = plugin.scope === 'resource'
      ? promptResource(`Workspace folder of the ${plugin.title ?? plugin.id} document`, plugin.views?.[0]?.resourceTypes?.[0] ?? 'document')
      : undefined;
    if (plugin.scope === 'resource' && !resource) return;
    const instance = await request({action: 'open', pluginId: plugin.id, bindingResource: resource});
    invalidateListing();
    if (tabEpoch !== epoch) return;
    dismiss(instance.id, true);
    const view = primaryView(instance);
    if (view) await openView(instance, view);
    else { active = 'plugins'; render(); refresh(true); }
  }

  async function refresh(fresh = false) {
    if (active !== 'plugins' || !scope) return;
    const key = scope.id;
    try {
      const {plugins, instances} = await listPlugins({fresh});
      const request = requestFor();
      if (active !== 'plugins' || scope?.id !== key) return;
      const view = node('div');
      view.append(node('h3', 'Plugins'));
      for (const plugin of plugins) {
        const running = instances.filter((instance) => instance.pluginId === plugin.id);
        const session = plugin.session ?? {override: null, enabled: !!plugin.enabled, profiles: ['workspace-basic', 'analysis-read']};
        const effective = !!session.enabled;
        const row = node('div');
        row.className = 'plugin-row';
        const head = node('div');
        head.className = 'plugin-head';
        const name = node('strong', `${plugin.title ?? plugin.id}`);
        if (plugin.version) name.append(node('code', ` v${plugin.version}`));
        head.append(name, node('span', pluginStatus(plugin, session)));
        row.append(head);
        if (plugin.available === false && (plugin.error || plugin.reason)) row.append(node('p', plugin.error || plugin.reason));
        const advanced = node('details');
        advanced.className = 'plugin-advanced';
        advanced.append(node('summary', 'Advanced'));
        const tools = [...new Map(running.flatMap(instance => instance.tools ?? []).map(tool => [tool.name, tool])).values()];
        const details = node('details');
        details.className = 'plugin-tools';
        details.append(node('summary', tools.length ? `Tools (${tools.length})` : 'Tools'));
        if (!tools.length) details.append(node('p', 'Open the plugin to discover its available tools.'));
        for (const tool of tools) {
          const item = node('details');
          item.append(node('summary', `${tool.name} · ${tool.group ?? 'workspace'} · ${tool.effect}`));
          item.append(node('p', tool.description));
          item.append(node('pre', JSON.stringify(tool.inputSchema, null, 2)));
          details.append(item);
        }
        advanced.append(details);
        if (plugin.package || Object.keys(plugin.sources ?? {}).length) {
          const source = node('details');
          source.className = 'plugin-tools';
          source.append(node('summary', 'Source & package'));
          for (const [label, path] of Object.entries({package: plugin.package, ...plugin.sources})) {
            if (!path) continue;
            const line = node('p', `${label}: `);
            line.append(node('code', path));
            source.append(line);
          }
          advanced.append(source);
        }
        row.append(advanced);
        if (!plugin.configured) {
          if (plugin.package) row.append(node('code', plugin.package));
          row.append(node('span', ' add it to config.json to use it'));
          view.append(row);
          continue;
        }
        const actions = node('div');
        actions.className = 'plugin-actions';
        actions.append(button(plugin.enabled ? 'Disable globally' : 'Enable globally', async () => {
          try { await request({action: 'set_enabled', pluginId: plugin.id, enabled: !plugin.enabled}); await refresh(true); }
          catch (error) { fail(view, error); }
        }));
        if (session.override === null) {
          actions.append(button(effective ? 'Disable in this session' : 'Enable in this session', async () => {
            try {
              await request({action: 'set_session', pluginId: plugin.id, enabled: !effective, profiles: session.profiles});
              await refresh(true);
            } catch (error) { fail(view, error); }
          }));
        } else {
          actions.append(button('Follow global setting', async () => {
            try {
              await request({action: 'set_session', pluginId: plugin.id, enabled: null, profiles: session.profiles});
              await refresh(true);
            } catch (error) { fail(view, error); }
          }));
        }
        if (plugin.settingsValid === false && plugin.settingsError) row.append(node('p', `Needs setup: ${plugin.settingsError}`));
        if (effective && plugin.settingsValid !== false) actions.append(button('Open\u2026', async () => {
          try { await openPlugin(plugin); } catch (error) { fail(view, error); }
        }));
        if (effective && plugin.settingsValid !== false && plugin.scope !== 'resource' && !running.length) {
          for (const sidebar of plugin.views?.filter(v => v.placement === 'sidebar' && ['webview','webapp'].includes(v.kind)) ?? []) {
            actions.append(button(sidebar.title, async () => {
              const epoch = tabEpoch;
              try {
                const instance = await request({action:'activate', pluginId:plugin.id});
                invalidateListing();
                if (epoch === tabEpoch) await openView(instance, sidebar);
              } catch (error) { if (epoch === tabEpoch) fail(view, error); }
            }));
          }
        }
        row.append(actions);
        if (effective) {
          const profiles = node('span');
          profiles.className = 'plugin-profiles';
          for (const profile of ['workflow-authoring', 'references']) {
            const label = node('label');
            const input = node('input');
            input.type = 'checkbox';
            input.checked = session.profiles.includes(profile);
            input.addEventListener('change', async () => {
              const next = input.checked
                ? [...new Set([...session.profiles, profile])]
                : session.profiles.filter((item) => item !== profile);
              input.disabled = true;
              try {
                await request({action: 'set_session', pluginId: plugin.id, enabled: session.override, profiles: next});
                await refresh(true);
              } catch (error) {
                input.disabled = false;
                input.checked = !input.checked;
                fail(view, error);
              }
            });
            label.append(input, node('span', profile));
            profiles.append(label);
          }
          advanced.append(profiles);
        }
        view.append(row);
        for (const instance of running) view.append(runningRow(instance, request, view));
      }
      managerSignature = instances.map((instance) => instance.id).join(',');
      manager.replaceChildren(view);
    } catch (error) { manager.replaceChildren(node('p', error.message)); }
  }

  function pluginStatus(plugin, session) {
    if (!plugin.configured) return ' \u00b7 installed, not configured';
    if (plugin.available === false) return ' \u00b7 package unavailable';
    if (plugin.settingsValid === false) return ' \u00b7 needs setup';
    if (session.override === false) return ' \u00b7 disabled in this session';
    if (session.override === true) {
      return plugin.enabled ? ' \u00b7 enabled in this session' : ' \u00b7 enabled in this session (globally off)';
    }
    return plugin.enabled ? ' \u00b7 enabled' : ' \u00b7 globally disabled';
  }

  /// One compact line per running instance: where it is bound, its extra views,
  /// and Stop. The main view is already the tab above.
  function runningRow(instance, request, view) {
    const row = node('div');
    row.className = 'plugin-sub';
    if (instance.bindingResource) row.append(node('code', instance.bindingResource.uri));
    const primary = primaryView(instance);
    for (const item of instance.views ?? []) {
      if (primary && item.id === primary.id && instance.autoPreview !== false) continue;
      row.append(button(item.title, () => {
        const resource = item.kind === 'builtin' && item.renderer !== 'diff'
          ? promptResource(`Workspace content path for ${item.title}`, item.resourceTypes?.[0])
          : undefined;
        if (item.kind === 'webview' || item.kind === 'webapp' || item.renderer === 'diff' || resource) {
          openView(instance, item, resource).catch((error) => fail(view, error));
        }
      }));
    }
    row.append(button('Stop', async () => {
      try { await request({action: 'close', instanceId: instance.id}); await sync(true); }
      catch (error) { fail(view, error); }
    }));
    return row;
  }

  function promptResource(message, type = 'document') {
    const path = window.prompt(message)?.trim();
    return path ? {uri: `workspace:///${path.split('/').map(encodeURIComponent).join('/')}`, type} : undefined;
  }

  function showExperts() {
    if (!expertsView) return;
    active = 'experts';
    render();
    loadExperts();
  }

  /// Host-rendered like the Marketplace: the signed catalog is browsed and
  /// installed by the server, so a webview never gains install authority.
  async function loadExperts(query = '') {
    if (!expertsView) return;
    const call = onExpert ?? (async () => ({items: []}));
    const allPages = async (request) => {
      let page = await call(request);
      page = page?.data ?? page ?? {};
      const items = [...(page.items ?? [])];
      while (page.next_cursor) {
        const next = await call({...request, cursor: page.next_cursor});
        page = next?.data ?? next ?? {};
        items.push(...(page.items ?? []));
      }
      return {...page, items};
    };
    const pane = node('div');
    pane.className = 'plugin-marketplace';
    const bar = node('div');
    bar.className = 'marketplace-bar';
    const search = node('input');
    search.placeholder = 'Search Experts';
    search.value = query;
    search.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') loadExperts(search.value.trim());
    });
    bar.append(search, button('Search', () => loadExperts(search.value.trim())));
    bar.append(button('Refresh', () => loadExperts(search.value.trim())));
    pane.append(bar);
    const list = node('div');
    list.className = 'marketplace-list';
    list.append(node('p', 'Loading signed Expert catalog…'));
    pane.append(list);
    expertsView.replaceChildren(pane);
    let market;
    let installed;
    try {
      [market, installed] = await Promise.all([
        allPages({action: 'browse', query, limit: 100}),
        allPages({action: 'list', limit: 100}).catch(() => ({items: []})),
      ]);
    } catch (error) {
      list.replaceChildren();
      fail(list, error);
      return;
    }
    // The host answers with the CLI envelope: {ok, schema_version, data}.
    market = market?.data ?? market ?? {};
    installed = installed?.data ?? installed ?? {};
    const ready = new Map();
    for (const item of installed?.items ?? []) {
      if (item.content_ready) ready.set(`${item.id}@${item.version}:${item.sha256}`, item);
    }
    const releases = (market?.items ?? []).filter((item) => item.source_kind === 'market');
    const latest = new Map();
    // The server orders stable releases by SemVer before paginating.
    for (const item of releases) {
      const key = `${item.market}:${item.id}`;
      if (!latest.has(key)) latest.set(key, item);
    }
    list.replaceChildren();
    const meta = node('p',
      `${latest.size} Expert(s) · ${releases.length} release(s) · markets ${(market?.markets ?? []).join(', ') || 'none'}`);
    meta.className = 'catalog-meta';
    list.append(meta);
    if (!latest.size) list.append(node('p', 'No matching release in the signed Expert market.'));
    for (const item of latest.values()) {
      const current = ready.get(`${item.id}@${item.version}:${item.sha256}`);
      const row = node('div');
      row.className = 'plugin-row marketplace-card';
      const head = node('div');
      head.className = 'plugin-card-head';
      const title = node('div');
      title.append(node('strong', `${item.id} ${item.version}`));
      head.append(title);
      row.append(head);
      if (item.description) {
        const description = node('p', item.description);
        description.className = 'catalog-meta';
        row.append(description);
      }
      const status = node('p', current ? 'Installed — choose it in the agent picker above' : `Available from ${item.market}`);
      status.className = 'catalog-meta';
      row.append(status);
      const actions = node('div');
      actions.className = 'marketplace-bar';
      if (current) {
        actions.append(button('Use now', () => {
          onSelectExpert?.(current.reference, scope?.id);
        }));
      } else {
        const install = button('Install', async () => {
          install.disabled = true;
          status.textContent = 'Downloading and verifying…';
          try {
            const result = await call({action: 'ensure', reference: item.reference, market: item.market,
              expected_pin: {ref: item.reference, sha256: item.sha256}});
            const prepared = result?.data?.reference ?? result?.reference;
            const usable = result?.data?.runtime_ready ?? result?.runtime_ready;
            status.textContent = usable
              ? 'Installed — choose it in the agent picker above'
              : `Installed ${prepared}, but its runtime is not ready`;
            install.remove();
            // Installing is enough: the picker refreshes and lists it, so the
            // extra "use" click is a shortcut, not a requirement.
            onExpertInstalled?.(scope?.id);
            if (prepared) {
              actions.append(button('Use now', () => {
                onSelectExpert?.(prepared, scope?.id);
              }));
            }
          } catch (error) {
            status.textContent = String(error.message ?? error);
            install.disabled = false;
          }
        });
        actions.append(install);
      }
      row.append(actions);
      list.append(row);
    }
  }

  async function switchTab(next) {
    if (!next) return;
    if (scope && scope.id === next.id && scope.workspace === next.workspace && scope.session_id === next.session_id) return;
    // The first sync binds the dock to a session: keep the pane the reader
    // already picked (Marketplace/Experts) instead of resetting to Plugins.
    const firstBind = !scope;
    restoring = Boolean(next.session_id);
    for (const cancel of installWatches) cancel();
    installWatches.clear();
    scope = next;
    tabEpoch++;
    listing = null;
    syncing = null;
    dismissed = new Set(read(dismissedKey(next), []));
    for (const panel of panels.values()) panel.dispose?.();
    panels.clear();
    sidebars.replaceChildren();
    body.replaceChildren();
    manager = node('div');
    manager.className = 'plugin-manager';
    changesView = node('div');
    changesView.className = 'plugin-panel';
    changesView.hidden = true;
    marketplaceView = node('div');
    marketplaceView.className = 'plugin-panel';
    marketplaceView.hidden = true;
    expertsView = node('div');
    expertsView.className = 'plugin-panel';
    expertsView.hidden = true;
    body.append(manager, changesView, marketplaceView, expertsView);
    if (!firstBind) active = 'plugins';
    render();
    refresh();
  }

  async function openWorkflow(target,nodeId=null) {
    const instance=await requestFor()({action:'open',pluginId:'gewu-workflow-studio'});
    invalidateListing();
    const view=instance.views.find(v=>v.id==='studio');
    if(!view) throw Error('Workflow Studio is unavailable');
    const key=stateKey(scope,instance,view);
    write(key,{...read(key,{}),target,focusNode:nodeId});
    const panel=panels.get(`${instance.id}/${view.id}`);
    if(panel) {active=`${instance.id}/${view.id}`;render();onShow?.();await panel.reload?.();}
    else await openView(instance,view,null);
  }
  // Revealing the dock can happen long after the seed a tab switch cached, so
  // that one lists again; a dock that stays visible must not add a request to
  // every tab message that re-mounts it.
  let revealed = false;
  return {
    switchTab, sync, agentResult, openWorkflow,
    setVisible: (on) => {
      if (on && !revealed) sync(true);
      revealed = on;
    },
  };
}
