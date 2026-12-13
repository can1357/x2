import { createUiHost } from '/x2-ui-host.mjs';

const mountEl = document.getElementById('app');
const telemetryEl = document.getElementById('telemetry');
const hrEditor = document.getElementById('hr-editor');
const hrStatus = document.getElementById('hr-status');

function renderTelemetry(stats) {
  const pills = [
    `instances:${stats.mountedInstances ?? 0}`,
    `slots:${stats.activeSlots ?? 0}`,
    `blocks:${stats.activeBlocks ?? 0}`,
    `topics:${stats.pubsubTopics ?? 0}`,
    `pubs:${stats.pubsubPublishes ?? 0}`,
    `memoHits:${stats.memoHits ?? 0}`,
    `domCreates:${stats.domCreates ?? 0}`,
    `domMoves:${stats.domMoves ?? 0}`,
    `domSetText:${stats.domSetText ?? 0}`,
    `lastOps:${stats.lastOpsCount ?? 0}`,
  ];
  if (stats.lastReloadTier) pills.push(`reload:${stats.lastReloadTier}`);
  telemetryEl.innerHTML = pills.map((p) => `<span class="t-pill">${p}</span>`).join('');
}

async function fetchText(url) {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`Failed to fetch ${url}: ${res.status}`);
  return res.text();
}

async function main() {
  const host = await createUiHost({
    moduleUrl: '/x2-browser.js',
    mountEl,
    onTelemetry: renderTelemetry,
    onError(msg) {
      hrStatus.textContent = `Boundary caught error (state preserved): ${msg}`;
      hrStatus.className = 'hr-status err';
    },
  });

  await host.init();

  const [statusPill, kanban, tsCounter, appTsx] = await Promise.all([
    fetchText('/components/status_pill.sui'),
    fetchText('/components/kanban.sui'),
    fetchText('/components/ts_counter.sui'),
    fetchText('/components/app.tsx'),
  ]);

  await host.writeFile('/app/status_pill.sui', statusPill);
  await host.writeFile('/app/kanban.sui', kanban);
  await host.writeFile('/app/ts_counter.sui', tsCounter);
  await host.writeFile('/app/app.tsx', appTsx);

  hrEditor.value = tsCounter;

  await host.mountTsx('/app/app.tsx');

  async function applyHotReload(source) {
    hrEditor.value = source;
    const res = await host.reloadSui('/app/ts_counter.sui', source);
    if (res.error) {
      hrStatus.textContent = `tier=${res.tier} | error preserved last-good state: ${res.error}`;
      hrStatus.className = 'hr-status err';
    } else {
      hrStatus.textContent = `Hot reload succeeded: tier=${res.tier}, instances=${res.instances}, domOps=${res.ops?.length ?? 0}`;
      hrStatus.className = 'hr-status';
    }
  }

  document.getElementById('btn-hr-apply').addEventListener('click', () => {
    void applyHotReload(hrEditor.value);
  });

  document.getElementById('btn-hr-style').addEventListener('click', () => {
    const next = hrEditor.value.includes('#38bdf8')
      ? hrEditor.value.replace('#38bdf8', '#f472b6')
      : hrEditor.value.replace('#f472b6', '#38bdf8');
    void applyHotReload(next);
  });

  document.getElementById('btn-hr-tpl').addEventListener('click', () => {
    const next = hrEditor.value.includes('Value: {count}')
      ? hrEditor.value.replace('Value: {count}', 'Live Hot-Reloaded Value: {count}')
      : hrEditor.value.replace('Live Hot-Reloaded Value: {count}', 'Value: {count}');
    void applyHotReload(next);
  });

  document.getElementById('btn-hr-broken').addEventListener('click', () => {
    void applyHotReload('<script lang="ts">\nfunction broken( {\n</script><div>bad</div>');
  });
}

main().catch((err) => {
  mountEl.innerHTML = `<div class="boot-banner" style="color:#f87171">Boot failed: ${String(err)}</div>`;
  console.error(err);
});
