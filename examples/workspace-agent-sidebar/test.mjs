import test from 'node:test';
import assert from 'node:assert/strict';
import { FixtureAdapter, PatchSession, normalizeContext } from './contract.mjs';

const ctx = { target: 'native-soil', route: '/notes/welcome', node: { id: 'body', role: 'textbox' }, symbol: { path: 'notes/welcome.md', range: [1, 4] }, instance: { id: 'dev-spore-notes', revision: 1 }, authorizedSource: true };

test('context defaults to personal Desktop and rejects unauthorized source', () => {
  assert.equal(normalizeContext(ctx).scope, 'personal-desktop');
  assert.throws(() => normalizeContext({ ...ctx, authorizedSource: false }), /authorized source/);
  assert.throws(() => normalizeContext({ ...ctx, target: 'third-party', scope: 'git-upstream' }), /cannot be upstreamed/);
});

test('patch lifecycle requires preview and passing tests, then supports undo and history', () => {
  const adapter = new FixtureAdapter();
  const session = new PatchSession(adapter, ctx);
  const plan = session.makePlan('Add a checklist for the next work');
  assert.ok(plan.diff.some((line) => line.kind === 'add'));
  assert.throws(() => session.apply(), /preview/);
  session.preview();
  assert.equal(session.test().pass, true);
  const before = adapter.note;
  session.apply();
  assert.match(adapter.note, /## Next/);
  assert.equal(session.history.at(-1).action, 'apply');
  session.undo();
  assert.equal(adapter.note, before);
  assert.equal(session.history.at(-1).action, 'undo');
});

test('secret-like prompts and unverifiable forks do not leak or mutate parent', () => {
  const adapter = new FixtureAdapter();
  const session = new PatchSession(adapter, ctx);
  assert.throws(() => session.makePlan('use api_key = abc'), /secret/);
  session.makePlan('Add a checklist');
  const fork = session.forkSession();
  assert.equal(fork.forked, true);
  assert.equal(fork.adapter.note, adapter.note);
  fork.makePlan('Add a checklist'); fork.preview(); fork.test(); fork.apply();
  assert.notEqual(fork.adapter.note, adapter.note);
});
