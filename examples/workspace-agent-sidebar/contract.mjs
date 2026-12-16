// Sidebar/agent patch contract. Pure model; no DOM, shell, secret or host I/O.
export const TARGETS = {
  'native-soil': { label: 'Native Soil Spore', apply: 'soil:vfs-mut', upstream: 'git', defaultScope: 'personal-desktop' },
  'owned-web': { label: 'First-party web app', apply: 'documented extension hook', upstream: 'git', defaultScope: 'personal-desktop' },
  'third-party': { label: 'Third-party website', apply: 'local browser overlay only', upstream: 'none', defaultScope: 'personal-browser-only' },
};
const SECRET = /(api[_-]?key|secret|password|token\s*=|BEGIN [A-Z ]*PRIVATE KEY)/i;
const ALLOWED_SCOPE = new Set(['personal-desktop', 'personal-browser-only', 'desktop-shared', 'git-upstream']);

export function normalizeContext(input = {}) {
  const target = TARGETS[input.target] ? input.target : 'native-soil';
  const scope = input.scope || TARGETS[target].defaultScope;
  if (!ALLOWED_SCOPE.has(scope)) throw new Error(`unsupported patch scope ${scope}`);
  if (target === 'third-party' && scope === 'git-upstream') throw new Error('third-party sites cannot be upstreamed from the sidebar');
  const route = String(input.route || '/').slice(0, 300);
  const node = input.node || null;
  const symbol = input.symbol || null;
  if (symbol && !input.authorizedSource) throw new Error('source symbol requires an authorized source range');
  const instance = input.instance || null;
  if (!instance?.id || !Number.isInteger(instance.revision)) throw new Error('context needs instance.id and instance.revision');
  return {
    target, scope, route,
    node: node ? { id: String(node.id || ''), role: String(node.role || ''), text: String(node.text || '').slice(0, 160) } : null,
    symbol: symbol ? { path: String(symbol.path || ''), range: Array.isArray(symbol.range) ? symbol.range.slice(0, 2) : null } : null,
    screenshot: input.screenshot || null,
    instance: { id: String(instance.id), revision: instance.revision },
    authorizedSource: Boolean(input.authorizedSource),
  };
}

export function diffLines(before, after) {
  const a = String(before).split('\n');
  const b = String(after).split('\n');
  const out = [];
  const max = Math.max(a.length, b.length);
  for (let i = 0; i < max; i++) {
    if (a[i] === b[i]) out.push({ kind: 'same', line: a[i] ?? '' });
    else {
      if (a[i] != null) out.push({ kind: 'remove', line: a[i] });
      if (b[i] != null) out.push({ kind: 'add', line: b[i] });
    }
  }
  return out;
}

export class FixtureAdapter {
  constructor(note = '# Welcome\n\nThis is a disposable first-party Soil dev Spore. Edit me from the sidebar.') {
    this.note = note;
    this.revision = 1;
    this.kind = 'first-party-soil-dev-spore';
    this.live = false;
  }
  read() { return { path: 'notes/welcome.md', body: this.note, revision: this.revision, instance: 'dev-spore-notes', live: false }; }
  plan(context, prompt) {
    const text = String(prompt || '').trim();
    if (!text) throw new Error('prompt is required');
    if (SECRET.test(text)) throw new Error('prompt contains secret-like material; the sidebar never forwards secrets');
    let after;
    if (/checklist|next step/i.test(text)) after = this.note.replace(/\n*$/, '\n\n## Next\n- [ ] Confirm the dev Spore boots\n- [ ] Capture route and selected node\n- [ ] Review the diff before apply');
    else if (/title/i.test(text)) after = this.note.replace(/^# .*/m, '# Welcome — edited');
    else after = this.note.replace(/\n*$/, `\n\n${text}`);
    const plan = {
      id: `plan-${Date.now().toString(36)}`,
      adapter: 'fixture',
      target: context.target,
      scope: context.scope,
      summary: `Fixture patch for ${context.instance.id} rev ${context.instance.revision}`,
      path: 'notes/welcome.md',
      before: this.note,
      after,
      diff: diffLines(this.note, after),
      test: null,
      previewed: false,
      applied: false,
    };
    return plan;
  }
  test(plan) {
    const pass = plan.after.length <= 4000 && plan.after !== plan.before && !SECRET.test(plan.after);
    return { pass, checks: [{ id: 'bounded-note', pass: plan.after.length <= 4000, detail: `${plan.after.length} bytes` }, { id: 'changed', pass: plan.after !== plan.before }, { id: 'no-secret-material', pass: !SECRET.test(plan.after) }] };
  }
  apply(plan) {
    this.note = plan.after;
    this.revision += 1;
    return { revision: this.revision, path: plan.path, body: this.note };
  }
  fork() {
    const child = new FixtureAdapter(this.note);
    child.revision = this.revision;
    return child;
  }
  undo(snapshot) {
    this.note = snapshot.body;
    this.revision += 1;
    return { revision: this.revision, path: snapshot.path, body: this.note };
  }
  authorizeUpstream() {
    throw new Error('fixture adapter has no Git remote; live Git upstream requires an explicit signed authorization and is not enabled');
  }
}

export class PatchSession {
  constructor(adapter, context) {
    this.adapter = adapter;
    this.context = normalizeContext(context);
    this.plan = null;
    this.previewed = false;
    this.tested = false;
    this.history = [];
    this.forked = false;
  }
  makePlan(prompt) {
    this.plan = this.adapter.plan(this.context, prompt);
    this.previewed = false;
    this.tested = false;
    return this.plan;
  }
  preview() {
    if (!this.plan) throw new Error('plan first');
    this.previewed = true;
    return this.plan.diff;
  }
  test() {
    if (!this.plan) throw new Error('plan first');
    this.plan.test = this.adapter.test(this.plan);
    this.tested = true;
    return this.plan.test;
  }
  apply() {
    if (!this.plan || !this.previewed) throw new Error('preview the diff before applying');
    if (!this.tested || !this.plan.test?.pass) throw new Error('tests must pass before applying');
    if (this.plan.applied) throw new Error('plan already applied');
    const before = { path: this.plan.path, body: this.plan.before };
    const after = this.adapter.apply(this.plan);
    this.plan.applied = true;
    this.history.push({ at: new Date().toISOString(), action: 'apply', scope: this.context.scope, before, after, plan: this.plan.id });
    return after;
  }
  undo() {
    const last = [...this.history].reverse().find((entry) => entry.action === 'apply');
    if (!last) throw new Error('nothing to undo');
    const restored = this.adapter.undo(last.before);
    this.history.push({ at: new Date().toISOString(), action: 'undo', scope: this.context.scope, restored, plan: last.plan });
    return restored;
  }
  forkSession() {
    const adapter = this.adapter.fork();
    const next = new PatchSession(adapter, this.context);
    next.forked = true;
    next.history.push({ at: new Date().toISOString(), action: 'fork', scope: this.context.scope });
    return next;
  }
  upstreamGit() {
    return this.adapter.authorizeUpstream();
  }
}
