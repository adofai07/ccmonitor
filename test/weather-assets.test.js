// The Weather theme's cove: the files in public/weather/ are exactly what its manifest lists, each as
// listed, within the size budget, valid glTF 2.0, documented in README.md, and free of local paths.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { homedir, userInfo } from 'node:os';
import { join, relative, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const realHome = homedir();
const realUser = (() => { try { return userInfo().username; } catch { return ''; } })();
const ROOT = fileURLToPath(new URL('..', import.meta.url));
const DIR = join(ROOT, 'public', 'weather');
const manifest = JSON.parse(readFileSync(join(DIR, 'manifest.json'), 'utf8'));
const listed = Object.entries(manifest.files);
const REQUIRED_OK = new Set(['KHR_mesh_quantization', 'KHR_texture_transform', 'KHR_materials_emissive_strength', 'EXT_texture_webp']);

const walk = (dir) => readdirSync(dir, { withFileTypes: true })
  .flatMap((e) => (e.isDirectory() ? walk(join(dir, e.name)) : [join(dir, e.name)]));
const sha8 = (buf) => createHash('sha256').update(buf).digest('hex').slice(0, 8);

test('every file the manifest lists is there, at its size and sha, as a plain file', () => {
  assert.ok(listed.length > 100, 'the cove has its files');
  for (const [name, { bytes, sha }] of listed) {
    const path = join(DIR, name);
    const info = statSync(path);
    assert.ok(info.isFile(), name);
    assert.equal(info.nlink, 1, `${name} has one name (the server refuses a hard link)`);
    assert.equal(info.size, bytes, name);
    assert.equal(sha8(readFileSync(path)), sha, name);
  }
});

test('every model and texture in the folder is listed, and nothing else is in it', () => {
  const names = new Set(listed.map(([name]) => name));
  const found = walk(DIR).map((p) => relative(DIR, p).split(sep).join('/'));
  for (const f of found.filter((f) => /\.(glb|webp)$/.test(f))) assert.ok(names.has(f), `${f} is listed`);
  assert.deepEqual(found.filter((f) => !/\.(glb|webp)$/.test(f)).sort(), ['LICENSE.txt', 'README.md', 'manifest.json', 'wx.js']);
  for (const [name] of listed) assert.match(name, /^[a-z0-9_]+(\/[a-z0-9_]+)*\/[a-z0-9_.]+\.(glb|webp)$/);
});

test('the cove is at most 25 MB', () => {
  const total = listed.reduce((s, [, f]) => s + f.bytes, 0);
  assert.ok(total <= 25e6, `${(total / 1e6).toFixed(2)} MB`);
});

test('every GLB is glTF 2.0, needing nothing beyond the extensions the loader knows', () => {
  for (const [name] of listed.filter(([n]) => n.endsWith('.glb'))) {
    const b = readFileSync(join(DIR, name));
    assert.equal(b.readUInt32LE(0), 0x46546c67, `${name}: glTF magic`);
    assert.equal(b.readUInt32LE(4), 2, `${name}: version 2`);
    assert.equal(b.readUInt32LE(8), b.length, `${name}: its length`);
    const length = b.readUInt32LE(12);
    assert.equal(b.readUInt32LE(16), 0x4e4f534a, `${name}: a JSON chunk first`);
    const gltf = JSON.parse(b.subarray(20, 20 + length).toString('utf8'));
    assert.equal(gltf.asset.version, '2.0', name);
    for (const ext of gltf.extensionsRequired || []) assert.ok(REQUIRED_OK.has(ext), `${name} requires ${ext}`);
  }
});

test('the notes beside the files describe the set that ships: each model\'s levels and textures, and the count', () => {
  const notes = readFileSync(join(DIR, 'README.md'), 'utf8');
  for (const m of manifest.models) {
    const row = notes.split('\n').find((l) => l.includes(`\`${m.id}/\``));
    assert.ok(row, `${m.id} has a row`);
    const cells = row.split('|').map((c) => c.trim());
    assert.equal(cells[5], m.lods.map((l) => l.lod).join(', '), `${m.id}: the levels shipped`);
    assert.equal(cells[6], m.tex.set, `${m.id}: the texture set`);
  }
  // and no row for a model that no longer ships
  const rows = [...notes.matchAll(/^\| \[[^\]]+\]\([^)]+\) \| `([a-z0-9_]+)\/` \| [a-z]+ \|/gm)].map((m) => m[1]);
  assert.deepEqual(rows.sort(), manifest.models.map((m) => m.id).sort());
  const glb = listed.filter(([n]) => n.endsWith('.glb')).length, total = listed.reduce((s, [, f]) => s + f.bytes, 0);
  assert.match(notes.replace(/\s+/g, ' '), new RegExp(`${listed.length} files \\(${glb} GLB, ${listed.length - glb} WebP\\), ${(total / 1e6).toFixed(1)} MB`));
});

test('no home path or user name in the manifest or the notes beside it', () => {
  for (const file of ['manifest.json', 'README.md', 'LICENSE.txt']) {
    const text = readFileSync(join(DIR, file), 'utf8');
    assert.doesNotMatch(text, /(^|["'\s(])(\/home\/|\/Users\/|\/root\/|\/tmp\/|[A-Za-z]:\\)/m, file);
    assert.ok(!text.includes(realHome), `${file} names no home directory`);
    if (realUser.length >= 3) assert.ok(!new RegExp(`\\b${realUser}\\b`, 'i').test(text), `${file} names no user`);
  }
});
