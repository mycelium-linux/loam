(() => {
  const win = document.querySelector('[data-window="store"]');
  if (!win) return;
  const tabs = [...win.querySelectorAll('[data-store-tab]')];
  const list = win.querySelector('#store-list');
  const sourceEl = win.querySelector('#store-source');
  const targetEl = win.querySelector('#store-target');
  const messageEl = win.querySelector('#store-message');
  const searchEl = win.querySelector('#store-search');
  const categoryEl = win.querySelector('#store-category');
  const refreshEl = win.querySelector('[data-store-refresh]');
  let active = 'installed';
  let catalog = null;
  let inventory = null;
  let updates = null;
  let pendingApproval = null;
  let timer = null;

  const desktop = () => {
    try { return localStorage.getItem('mycelium.desktop') || 'personal'; }
    catch { return 'personal'; }
  };
  const esc = (value) => String(value ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
  const short = (value) => typeof value === 'string' && value.length > 16 ? `${value.slice(0, 10)}…${value.slice(-4)}` : (value || '—');
  const listText = (values) => (Array.isArray(values) ? values : []).join(', ');

  function showMessage(text, kind = 'info', extra = '') {
    if (!text) { messageEl.hidden = true; messageEl.innerHTML = ''; return; }
    messageEl.hidden = false;
    messageEl.dataset.kind = kind;
    messageEl.innerHTML = `<div>${esc(text)}</div>${extra}`;
  }

  async function api(path, options = {}) {
    const response = await fetch(path, {
      headers: { accept: 'application/json', ...(options.body ? { 'content-type': 'application/json' } : {}) },
      ...options,
    });
    const body = await response.json().catch(() => ({}));
    if (!response.ok || body.ok === false) {
      const error = body.error || {};
      const failure = new Error(error.message || body.error || `${response.status}`);
      failure.code = error.code || `http-${response.status}`;
      failure.details = error.details || null;
      throw failure;
    }
    return body;
  }

  function sourceLabel() {
    const source = (catalog?.source) || {};
    const state = source.state || 'unknown';
    sourceEl.dataset.state = state;
    if (state === 'verified') {
      sourceEl.textContent = `${source.name || 'store'} · verified checkpoint ${source.checkpoint ?? '?'}`;
    } else if (state === 'offline') {
      sourceEl.textContent = 'Catalog offline · installed inventory still local';
    } else {
      sourceEl.textContent = `Catalog ${state} · cannot install`;
    }
  }

  function targetLabel(data) {
    const target = data?.target || {};
    const node = target.node || data?.node?.id || 'this node';
    const d = target.desktop || desktop();
    targetEl.textContent = `Target ${node} · ${d}`;
  }

  function pills(row, extra = []) {
    const items = [];
    const state = row.state || 'unknown';
    const tone = state === 'healthy' || state === 'installed' || state === 'current' ? 'good'
      : state === 'disabled' || state === 'unmanaged' || state === 'unknown' || state === 'available' ? 'warn'
      : state === 'degraded' || state === 'drifted' || state === 'unverified' ? 'bad' : '';
    items.push(`<span class="store-pill ${tone}">${esc(state)}</span>`);
    if (row.verified === true) items.push('<span class="store-pill good">signed catalog</span>');
    if (row.signature?.status) items.push(`<span class="store-pill ${row.signature.status === 'verified-at-install' ? 'good' : 'warn'}">${esc(row.signature.status)}</span>`);
    if (row.compatible === false) items.push('<span class="store-pill bad">incompatible</span>');
    if (row.package_available === false) items.push('<span class="store-pill bad">package missing</span>');
    for (const value of extra) if (value) items.push(value);
    return `<div class="store-pills">${items.join('')}</div>`;
  }

  function actionButton(label, action, attrs = '', primary = false) {
    return `<button type="button" class="${primary ? 'primary' : ''}" data-store-action="${esc(action)}" ${attrs}>${esc(label)}</button>`;
  }

  function renderInstalled() {
    const query = (searchEl.value || '').trim().toLowerCase();
    const rows = (inventory?.installed || []).filter((row) => {
      if (!query) return true;
      return `${row.id} ${row.name} ${row.title} ${row.version} ${row.digest || ''}`.toLowerCase().includes(query);
    });
    if (!rows.length) {
      list.innerHTML = '<div class="store-empty">No installed Spores or commands match this view.</div>';
      return;
    }
    list.innerHTML = rows.map((row) => {
      const grants = row.permissions || [];
      const actions = [];
      const surface = row.default_surface || (row.surfaces && row.surfaces[0]?.name);
      if (surface && row.kind === 'spore' && !row.disabled) actions.push(actionButton('Open', 'open', `data-id="${esc(row.id)}" data-surface="${esc(surface)}"`, true));
      if (row.managed && row.previous) actions.push(actionButton('Rollback', 'rollback', `data-id="${esc(row.id)}"`));
      if (row.managed) {
        actions.push(actionButton(row.disabled ? 'Enable' : 'Disable', row.disabled ? 'enable' : 'disable', `data-id="${esc(row.id)}"`));
        actions.push(actionButton('Uninstall', 'uninstall', `data-id="${esc(row.id)}"`));
      }
      return `<article class="store-row" data-row="${esc(row.id)}">
        <div class="store-row-head">
          <span class="store-mark">${esc((row.title || row.name || '?').slice(0, 1).toUpperCase())}</span>
          <div class="store-row-title"><strong>${esc(row.title || row.name || row.id)}</strong><small>${esc(row.id)} · v${esc(row.version)} · ${esc(row.kind || 'spore')}/${esc(row.role || 'package')} · ${esc(row.desktop || 'node')}</small></div>
          ${pills(row, [row.running ? '<span class="store-pill good">running</span>' : ''])}
        </div>
        <p>${esc(row.summary || 'No summary in the installed manifest.')}</p>
        <div class="store-meta"><span>digest <code title="${esc(row.digest)}">${esc(short(row.digest))}</code></span><span>generation <code>${esc(short(row.generation))}</code></span><span>signature ${esc(row.signature?.status || 'unknown')}</span><span>health ${esc(row.health?.status || 'unknown')}</span>${row.commands?.length ? `<span>commands ${esc(listText(row.commands.map((c) => c.name)))}</span>` : ''}</div>
        <div class="store-caps">permissions: ${grants.length ? grants.map((g) => `<code>${esc(g)}</code>`).join(' ') : 'none declared'}</div>
        ${row.health?.issues?.length ? `<div class="store-caps">health issues: ${esc(row.health.issues.map((i) => i.kind).join(', '))}</div>` : ''}
        <div class="store-actions">${actions.join('')}</div>
      </article>`;
    }).join('');
  }

  function renderDiscover() {
    const source = catalog?.source || {};
    if (source.state !== 'verified') {
      list.innerHTML = `<div class="store-empty">${esc(source.reason || 'The signed Store catalog is offline or unverified. No install actions are enabled.')}</div>`;
      return;
    }
    const rows = catalog?.entries || [];
    if (!rows.length) {
      list.innerHTML = '<div class="store-empty">No signed catalog entries match this view.</div>';
      return;
    }
    list.innerHTML = rows.map((row) => {
      const actions = [];
      if (row.state === 'installed') actions.push('<span class="store-pill good">installed</span>');
      else if (row.state === 'update') actions.push(actionButton('Update', 'update', `data-id="${esc(row.id)}" data-digest="${esc(row.digest)}"`, true));
      else {
        const disabled = row.verified !== true || row.compatible === false || row.package_available === false;
        actions.push(actionButton('Install', 'install', `data-id="${esc(row.id)}" data-digest="${esc(row.digest)}" ${disabled ? 'disabled' : ''}`, true));
      }
      return `<article class="store-row" data-row="${esc(row.id)}">
        <div class="store-row-head">
          <span class="store-mark">${esc((row.title || row.name || '?').slice(0, 1).toUpperCase())}</span>
          <div class="store-row-title"><strong>${esc(row.title || row.name || row.id)}</strong><small>${esc(row.id)} · v${esc(row.version)} · ${esc(row.publisher || 'unknown publisher')}</small></div>
          ${pills(row)}
        </div>
        <p>${esc(row.description || row.summary || 'No description in this catalog entry.')}</p>
        <div class="store-meta">
          <span>digest <code title="${esc(row.digest)}">${esc(short(row.digest))}</code></span>
          <span>categories ${esc(listText(row.categories) || 'uncategorized')}</span>
          <span>requires ${esc(listText(row.requirements?.devices) || 'any device')}${row.requirements?.hardware?.length ? ` · ${esc(listText(row.requirements.hardware))}` : ''}</span>
          <span>install target ${esc(row.install_target?.node)} / ${esc(row.install_target?.desktop)}</span>
        </div>
        <div class="store-caps">permissions: ${(row.permissions || []).length ? row.permissions.map((g) => `<code>${esc(g)}</code>`).join(' ') : 'none declared'}</div>
        ${row.incompatible_reason ? `<div class="store-caps">incompatible: ${esc(row.incompatible_reason)}</div>` : ''}
        ${row.package_available === false ? '<div class="store-caps">The signed package bytes are not present on this host, so install is disabled.</div>' : ''}
        <div class="store-actions">${actions.join('')}</div>
      </article>`;
    }).join('');
  }

  function renderUpdates() {
    const rows = updates?.updates || [];
    const rollbacks = updates?.rollback_available || [];
    if (!rows.length && !rollbacks.length) {
      list.innerHTML = `<div class="store-empty">${updates?.source?.state === 'verified' ? 'Every installed Spore matches the signed catalog.' : 'No signed catalog is available; no update actions are enabled.'}</div>`;
      return;
    }
    const updateHtml = rows.map((row) => `<article class="store-row" data-row="${esc(row.id)}">
      <div class="store-row-head">
        <span class="store-mark">${esc((row.name || row.id || '?').slice(0, 1).toUpperCase())}</span>
        <div class="store-row-title"><strong>${esc(row.name || row.id)}</strong><small>${esc(row.id)} · ${esc(row.from)} → ${esc(row.to)}</small></div>
        <div class="store-pills"><span class="store-pill warn">${esc(row.class)}</span><span class="store-pill">${esc(row.progress || 'ready')}</span>${row.automatic ? '<span class="store-pill good">automatic</span>' : '<span class="store-pill">manual</span>'}</div>
      </div>
      <p>${esc(row.reason || '')}</p>
      <div class="store-meta"><span>health ${esc(row.health?.status || 'unknown')}</span><span>policy ${esc(row.policy || 'manual')}</span><span>digest <code title="${esc(row.digest)}">${esc(short(row.digest))}</code></span></div>
      <div class="store-actions">
        ${actionButton('Update', 'update', `data-id="${esc(row.id)}" data-digest="${esc(row.digest)}"`, true)}
        ${actionButton(row.policy === 'automatic' ? 'Make manual' : 'Make automatic', 'policy', `data-id="${esc(row.id)}" data-mode="${row.policy === 'automatic' ? 'manual' : 'automatic'}"`)}
      </div>
    </article>`).join('');
    const rollbackHtml = rollbacks.map((row) => `<article class="store-row">
      <div class="store-row-head">
        <span class="store-mark">↺</span>
        <div class="store-row-title"><strong>${esc(row.id)}</strong><small>rollback available · current ${esc(short(row.current_digest))} · previous ${esc(short(row.previous_generation))}</small></div>
        <div class="store-pills"><span class="store-pill warn">rollback available</span></div>
      </div>
      <div class="store-actions">${actionButton('Rollback to previous', 'rollback', `data-id="${esc(row.id)}"`)}</div>
    </article>`).join('');
    list.innerHTML = updateHtml + rollbackHtml;
  }

  function updateCategories() {
    const selected = categoryEl.value;
    const cats = catalog?.categories || [];
    categoryEl.innerHTML = '<option value="">All categories</option>' + cats.map((cat) => `<option value="${esc(cat)}">${esc(cat)}</option>`).join('');
    categoryEl.value = cats.includes(selected) ? selected : '';
  }

  function render() {
    sourceLabel();
    tabs.forEach((tab) => tab.setAttribute('aria-selected', String(tab.dataset.storeTab === active)));
    const showSearch = active !== 'updates';
    searchEl.hidden = !showSearch;
    categoryEl.hidden = active !== 'discover';
    if (active === 'installed') renderInstalled();
    else if (active === 'discover') renderDiscover();
    else renderUpdates();
  }

  async function loadAll() {
    showMessage('');
    const d = encodeURIComponent(desktop());
    const q = encodeURIComponent((searchEl.value || '').trim());
    const cat = encodeURIComponent(categoryEl.value || '');
    try {
      const [inv, catRes, upd] = await Promise.all([
        api(`/api/spore/store/inventory?desktop=${d}`),
        api(`/api/spore/store/catalog?desktop=${d}&q=${q}&category=${cat}`),
        api(`/api/spore/store/updates?desktop=${d}`),
      ]);
      inventory = inv;
      catalog = catRes;
      updates = upd;
      targetLabel(inv);
      updateCategories();
      render();
    } catch (error) {
      showMessage(`${error.code || 'error'}: ${error.message}`, 'error');
      render();
    }
  }

  async function refreshAfterAction(result) {
    if (result?.inventory) inventory = result.inventory;
    const d = encodeURIComponent(desktop());
    const q = encodeURIComponent((searchEl.value || '').trim());
    const cat = encodeURIComponent(categoryEl.value || '');
    const [catRes, upd] = await Promise.all([
      api(`/api/spore/store/catalog?desktop=${d}&q=${q}&category=${cat}`),
      api(`/api/spore/store/updates?desktop=${d}`),
    ]);
    catalog = catRes;
    updates = upd;
    targetLabel(inventory || catRes);
    updateCategories();
    render();
  }

  async function runAction(action, payload, label) {
    pendingApproval = null;
    showMessage(`${label}…`, 'info');
    try {
      const result = await api(`/api/spore/store/${action}`, { method: 'POST', body: JSON.stringify(payload) });
      await refreshAfterAction(result);
      showMessage(`${label} complete`, 'ok');
    } catch (error) {
      if (error.code === 'permission-approval-required' && error.details) {
        pendingApproval = { action, payload };
        const added = error.details.added || [];
        showMessage(`${label} needs explicit permission approval`, 'warn',
          `<ul>${added.map((grant) => `<li><code>${esc(grant)}</code></li>`).join('')}</ul>` +
          `<button type="button" data-store-approve="${esc(action)}">Approve permissions and ${esc(action)}</button>`);
        return;
      }
      showMessage(`${error.code || 'error'}: ${error.message}`, 'error');
    }
  }

  win.addEventListener('click', async (event) => {
    const tab = event.target.closest('[data-store-tab]');
    if (tab) { active = tab.dataset.storeTab; showMessage(''); render(); if (active === 'discover' && !catalog) await loadAll(); return; }
    if (event.target.closest('[data-store-refresh]')) { await loadAll(); return; }
    const approve = event.target.closest('[data-store-approve]');
    if (approve && pendingApproval) {
      const { action, payload } = pendingApproval;
      pendingApproval = null;
      await runAction(action, { ...payload, approve_permissions: true }, `${action} ${payload.id}`);
      return;
    }
    const button = event.target.closest('[data-store-action]');
    if (!button) return;
    const action = button.dataset.storeAction;
    const id = button.dataset.id;
    if (action === 'open') {
      try {
        const result = await api('/api/spore/launch', { method: 'POST', body: JSON.stringify({ id, surface: button.dataset.surface || '', native: true }) });
        showMessage(`Opened ${id}${result.running ? '' : ''}`, 'ok');
      } catch (error) {
        showMessage(`open failed: ${error.code || ''} ${error.message}`, 'error');
      }
      return;
    }
    if (action === 'install' || action === 'update') {
      await runAction(action, { id, digest: button.dataset.digest, desktop: desktop() }, `${action} ${id}`);
      return;
    }
    if (action === 'rollback') {
      if (!window.confirm(`Roll back ${id} to its previous installed generation?`)) return;
      await runAction('rollback', { id, desktop: desktop() }, `rollback ${id}`);
      return;
    }
    if (action === 'uninstall') {
      if (!window.confirm(`Uninstall ${id}? Managed package files are removed; user data is retained.`)) return;
      await runAction('uninstall', { id, desktop: desktop() }, `uninstall ${id}`);
      return;
    }
    if (action === 'disable' || action === 'enable') {
      await runAction(action, { id, desktop: desktop() }, `${action} ${id}`);
      return;
    }
    if (action === 'policy') {
      await runAction('policy', { id, mode: button.dataset.mode }, `policy ${id}`);
    }
  });

  searchEl.addEventListener('input', () => {
    clearTimeout(timer);
    timer = setTimeout(() => { void loadAll(); }, 180);
  });
  categoryEl.addEventListener('change', () => { void loadAll(); });

  const params = new URLSearchParams(location.search);
  const requestedTab = params.get('tab');
  if (requestedTab === 'installed' || requestedTab === 'discover' || requestedTab === 'updates') {
    active = requestedTab;
  }
  if (params.get('q')) searchEl.value = params.get('q');
  if (params.get('category')) categoryEl.dataset.requested = params.get('category');
  if (params.get('app') === 'store') {
    window.setTimeout(() => document.querySelector('[data-open="store"]')?.click(), 60);
  }
  void loadAll().then(() => {
    if (categoryEl.dataset.requested) {
      categoryEl.value = categoryEl.dataset.requested;
      return loadAll();
    }
  });
})();
