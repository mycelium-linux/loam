import { FixtureAdapter, PatchSession, diffLines, normalizeContext, TARGETS } from './contract.mjs';

const $ = (s) => document.querySelector(s);
const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const adapter = new FixtureAdapter();
let selected = 'title';
let session = null;
let plan = null;
let undoAvailable = false;

const context = () => normalizeContext({
  target: $('#target').value,
  route: '/notes/welcome',
  node: { id: selected, role: selected === 'title' ? 'heading' : 'textbox', text: selected === 'title' ? $('#note-title').textContent : $('#note-body').value.slice(0, 80) },
  symbol: { path: 'notes/welcome.md', range: selected === 'title' ? [1, 1] : [3, 12] },
  instance: { id: 'dev-spore-notes', revision: adapter.revision },
  authorizedSource: true,
  scope: $('#target').value === 'third-party' ? 'personal-browser-only' : 'personal-desktop',
});
function paintContext() {
  const c = context();
  $('#ctx-route').textContent = c.route;
  $('#ctx-node').textContent = `${c.node.id} · ${c.node.role}`;
  $('#ctx-symbol').textContent = `${c.symbol.path} · L${c.symbol.range.join('–L')}`;
  $('#ctx-instance').textContent = `${c.instance.id} · rev ${c.instance.revision}`;
  $('#ctx-scope').textContent = c.scope;
  if (!session) session = new PatchSession(adapter, c);
  else session.context = c;
  $('#target').disabled = false;
}
function note() { $('#note-body').value = adapter.note; $('#instance-label').textContent = `${adapter.read().instance} · rev ${adapter.revision}`; }
function error(text) { const el = $('#error'); el.textContent = text; el.hidden = !text; }
function renderDiff(diff) { $('#diff').innerHTML = diff.map((d) => `<div class="${d.kind}">${d.kind === 'add' ? '+' : d.kind === 'remove' ? '−' : ' '} ${esc(d.line)}</div>`).join(''); }
function renderHistory() { const items = session?.history || []; $('#history-count').textContent = String(items.length); $('#history').innerHTML = items.length ? items.map((h) => `<li><b>${esc(h.action)}</b> · ${esc(h.scope)}<br>${esc(h.at)}${h.plan ? ` · ${esc(h.plan)}` : ''}</li>`).join('') : '<li class="empty">No patch history yet.</li>'; $('#undo').disabled = !items.some((h) => h.action === 'apply'); }
function setState(text, cls = 'accent') { const el = $('#plan-state'); el.textContent = text; el.className = `badge ${cls}`; }
function resetPlan() { plan = null; $('#diff-card').hidden = true; $('#preview').disabled = true; $('#test').disabled = true; $('#apply').disabled = true; $('#fork').disabled = true; }

$('#capture').addEventListener('click', () => { paintContext(); error(''); });
$('#target').addEventListener('change', () => { paintContext(); const t = $('#target').value; $('#connection').textContent = t === 'third-party' ? 'Third-party · local only' : t === 'owned-web' ? 'Owned web · fixture' : 'Fixture · offline'; $('#boundary').textContent = t === 'third-party' ? 'Third-party scope is local-browser-only. No upstream, VFS, or source access.' : 'Apply requires preview + passing tests. Scope defaults to personal Desktop. Git upstream is locked.'; });
$('#note-title').addEventListener('focus', () => { selected = 'title'; paintContext(); });
$('#note-body').addEventListener('focus', () => { selected = 'body'; paintContext(); });

$('#plan').addEventListener('click', () => {
  error(''); resetPlan();
  try {
    const c = context(); session.context = c;
    plan = session.makePlan($('#prompt').value);
    $('#diff-card').hidden = false; $('#plan-summary').textContent = plan.summary;
    renderDiff(plan.diff); setState('drafted', 'accent');
    $('#preview').disabled = false; $('#test').disabled = false; $('#fork').disabled = false;
  } catch (e) { error(e.message); }
});
$('#preview').addEventListener('click', () => { try { session.preview(); setState('previewed', 'warn'); $('#test').disabled = false; } catch (e) { error(e.message); } });
$('#test').addEventListener('click', () => { try { const result = session.test(); setState(result.pass ? 'tests pass' : 'tests fail', result.pass ? 'ok' : 'bad'); $('#apply').disabled = !result.pass; if (!result.pass) error(result.checks.filter((c) => !c.pass).map((c) => c.id).join(', ')); else error(''); } catch (e) { error(e.message); } });
$('#apply').addEventListener('click', () => { try { if (context().target === 'third-party') throw new Error('third-party target is local-browser-only; fixture apply is disabled'); session.apply(); note(); setState('applied', 'ok'); $('#undo').disabled = false; $('#apply').disabled = true; renderHistory(); } catch (e) { error(e.message); } });
$('#undo').addEventListener('click', () => { try { session.undo(); note(); setState('undone', 'warn'); renderHistory(); } catch (e) { error(e.message); } });
$('#fork').addEventListener('click', () => { try { session = session.forkSession(); resetPlan(); setState('forked', 'accent'); renderHistory(); note(); } catch (e) { error(e.message); } });

note(); paintContext(); renderHistory(); resetPlan();
$('#prompt').value = 'Add a three-step checklist for the next work';
