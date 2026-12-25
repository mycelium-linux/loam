#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0 OR MIT
// Host shim (labelled): file IO + manifest parsing only. All check logic,
// glob, regex-lite, license verdicts run in plain Soil (check.soil beside
// this file) in the Soil REPL wasm evaluator. Production host: Loam image /
// fpl CLI supplying same data; checker rules stay Soil data.
// Evaluator discovery: $SOIL_LANG, .githooks/factory/soil-lang,
// ~/workspace/soil-lang, ~/soil-lang, ~/src/soil-lang. Exit 3 if absent.
import fs from 'fs'; import path from 'path'; import os from 'os';
const root = path.dirname(new URL(import.meta.url).pathname);
const candidates = [process.env.SOIL_LANG, path.join(root, 'soil-lang'),
  path.join(os.homedir(), 'workspace/soil-lang'),
  path.join(os.homedir(), 'soil-lang'),
  path.join(os.homedir(), 'src/soil-lang')].filter(Boolean);
const soil = candidates.find(c =>
  fs.existsSync(path.join(c, 'site/repl/soil_repl_wasm.js')) &&
  fs.existsSync(path.join(c, 'core/prelude.soil')));
if (!soil) { console.error('FACTORY WARN: Soil evaluator not found (set SOIL_LANG); checks skipped, warn-only rollout'); process.exit(3); }
const { initSync, Session } = await import(path.join(soil, 'site/repl/soil_repl_wasm.js'));
initSync({ module: fs.readFileSync(path.join(soil, 'site/repl/soil_repl_wasm_bg.wasm')) });
const s = new Session(fs.readFileSync(path.join(soil, 'core/prelude.soil'), 'utf8'));
const load = f => { const r = s.eval(fs.readFileSync(f, 'utf8')); if (r !== 'nil') throw new Error(`${f}: ${r}`); };
load(path.join(root, 'check.soil'));
const q = x => JSON.stringify(x);
const list = xs => `(list ${xs.join(' ')})`;
function runManifest(text, existing = []) {
  const entries = [], added = [], waivers = [], deps = []; let prior = false, deleted = 0;
  for (const raw of text.split('\n')) {
    if (!raw || raw.startsWith('#')) continue;
    const p = raw.split('\t');
    if (p[0] === 'W') waivers.push(list(p.slice(1, 5).map(q)));
    else if (p[0] === 'P') prior = true;
    else if (p[0] === 'DEP') deps.push(list([q(p[1]), q(p[2] || '')]));
    else if (p[0] === '+') added.push(list([q(p[1]), q(p.slice(2).join('\t'))]));
    else { if (p[0] === 'D') deleted++; entries.push(list([q(p[0]), q(p[1]), q(p[2] || '')])); }
  }
  const today = new Date().toISOString().slice(0, 10);
  const expr = `(check/verdict (check/run ${list(entries)} ${list(added)} ${list(waivers)} ${prior ? '#t' : '#f'} ${list(existing.map(q))} "${today}" ${list(deps)}) ${added.length} ${deleted})`;
  const r = s.eval(expr);
  if (r.startsWith('error')) throw new Error(r);
  return JSON.parse(r.replace(/\\u\{([0-9a-fA-F]+)\}/g, (_, h) => '\\u' + h.padStart(4, '0')));
}
const [manifest, existingFile] = process.argv.slice(2);
const existing = existingFile ? fs.readFileSync(existingFile, 'utf8').split('\n').filter(l => l.trim().length > 12) : [];
const out = runManifest(fs.readFileSync(manifest, 'utf8'), existing);
console.log(out);
process.exit(/blocks=[1-9]/.test(out) ? 1 : 0);
