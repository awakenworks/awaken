// Build a standalone distribution of the canonical projection, never a second reducer.
import { createHash } from 'node:crypto';
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, isAbsolute, join, resolve, sep } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath, pathToFileURL } from 'node:url';
import ts from 'typescript';

const packageRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const repositoryRoot = resolve(packageRoot, '../..');
const oracleRoot = resolve(packageRoot, '../managed-sdk-oracle');
const sdkTypes = new Map([
  ['BetaManagedAgentsSession', 'sessions'],
  ['BetaManagedAgentsSessionEvent', 'events'],
  ['BetaManagedAgentsStreamSessionEvents', 'events'],
]);

const canonicalText = text => text.replaceAll('\r\n', '\n');
/** RFC 1952 permits the unknown OS marker; flags and timestamp stay closed. */
export function canonicalPackageBytes(bytes) {
  if (bytes.length < 18 || bytes.subarray(0, 8).toString('hex') !== '1f8b080000000000') throw Error('Unexpected package gzip header');
  const result = Buffer.from(bytes);
  result[9] = 255;
  return result;
}
export function sourceInputsSha256(files) {
  const digest = createHash('sha256');
  for (const file of files) {
    const bytes = Buffer.from(canonicalText(file.toString('utf8')), 'utf8');
    digest.update(String(bytes.length) + ':'); digest.update(bytes);
  }
  return digest.digest('hex');
}

export function portableArtifacts(manifest, selectedSdk, files, sourceDigest) {
  files = Object.fromEntries(Object.entries(files).map(([name, value]) => [name, canonicalText(value)]));
  const version = /^npm:@anthropic-ai\/sdk@(\d+\.\d+\.\d+)$/.exec(selectedSdk)?.[1];
  if (!version || !/^[a-f0-9]{64}$/.test(sourceDigest)) throw Error('Exact selected SDK and source digest are required');
  const declarations = ts.createSourceFile('index.d.ts', files.declarations, ts.ScriptTarget.Latest, true);
  const imports = declarations.statements.filter(node => ts.isImportDeclaration(node)
    && node.moduleSpecifier.text === '@awaken/managed-sdk-oracle/current-types');
  if (imports.length !== 1) throw Error('Expected one canonical current-types import');
  const names = imports[0].importClause?.namedBindings;
  if (!names || !ts.isNamedImports(names)) throw Error('Canonical current-types import must be named');
  const grouped = new Map();
  for (const item of names.elements) {
    const family = sdkTypes.get(item.name.text);
    if (!family || item.propertyName) throw Error('Unmapped canonical SDK type: ' + item.name.text);
    grouped.set(family, [...(grouped.get(family) ?? []), item.name.text]);
  }
  const publicTypes = [...grouped].map(([family, values]) =>
    `import type { ${values.join(', ')} } from "@anthropic-ai/sdk/resources/beta/sessions/${family}";`).join('\n');
  const typeImport = imports[0];
  const rewritten = files.declarations.slice(0, typeImport.getStart(declarations)) + publicTypes + files.declarations.slice(typeImport.end);
  const localWire = text => text.replaceAll('@awaken/managed-sdk-oracle/current-wire', './current-wire.js');
  const result = {
    'dist/index.js': localWire(files.runtime),
    'dist/index.d.ts': localWire(rewritten),
    'dist/current-wire.js': files.wireRuntime,
    'dist/current-wire.d.ts': files.wireDeclarations,
  };
  for (const [name, value] of Object.entries(result)) {
    const parsed = ts.createSourceFile(name, value, ts.ScriptTarget.Latest, true);
    const visit = node => {
      const module = ts.isImportDeclaration(node) || ts.isExportDeclaration(node) ? node.moduleSpecifier
        : ts.isImportTypeNode(node) && ts.isLiteralTypeNode(node.argument) ? node.argument.literal
          : ts.isCallExpression(node) && node.expression.kind === ts.SyntaxKind.ImportKeyword ? node.arguments[0] : undefined;
      const allowed = name.endsWith('.d.ts') ? ['./current-wire.js', '@anthropic-ai/sdk/resources/beta/sessions/events', '@anthropic-ai/sdk/resources/beta/sessions/sessions'] : ['./current-wire.js'];
      if (module && (!ts.isStringLiteral(module) || !allowed.includes(module.text))) throw Error('Non-portable artifact: ' + name);
      ts.forEachChild(node, visit);
    };
    visit(parsed);
    if (/[A-Z]:\\|\/build\/scratch\//.test(value)) throw Error('Machine path in artifact: ' + name);
  }
  const distribution = {
    name: manifest.name, version: manifest.version, description: manifest.description,
    license: manifest.license, private: true, type: 'module', files: ['dist', 'README.md', 'TESTING.md', 'LICENSE'],
    exports: { '.': { types: './dist/index.d.ts', import: './dist/index.js' } },
    dependencies: { '@anthropic-ai/sdk': version }, engines: { node: '>=22' },
  };
  return { ...result, 'package.json': JSON.stringify(distribution, null, 2) + '\n',
    'dist/provenance.json': JSON.stringify({ package: manifest.name, version: manifest.version, sdk: version, sourceInputsSha256: sourceDigest }, null, 2) + '\n' };
}

export function packageManager(args, cwd, options = {}) {
  const entry = process.env.npm_execpath;
  if (!entry || !isAbsolute(entry) || !/pnpm\.(?:cjs|mjs|js)$/.test(entry)) throw Error('Run through the pinned pnpm package script');
  const result = spawnSync(process.execPath, [entry, ...args], { cwd, encoding: 'utf8', maxBuffer: 8 * 1024 * 1024, ...options });
  if (result.error || result.status !== 0) throw Error(`${args[0]} failed: ${result.error?.message ?? ''}\n${result.stderr ?? ''}${result.stdout ?? ''}`);
  return result.stdout;
}

const unquote = text => text.replace(/^'(.*)'$/, '$1');

// Exact versions of every package `roots` ([[name, version]]) reaches in the
// workspace lockfile's snapshots, for an external consumer's overrides. A fresh
// consumer otherwise resolves newer versions than the workspace verified, which
// the shared store lacks, so its install reached the public registry and a
// timeout there failed the gate as if the package were broken.
export function lockedClosure(lockText, roots) {
  const snapshots = new Map();
  let inSnapshots = false, key = null, section = null;
  for (const line of lockText.split('\n')) {
    let match;
    if (/^\S/.test(line)) { inSnapshots = line === 'snapshots:'; key = null; continue; }
    if (!inSnapshots) continue;
    if ((match = /^  (\S.*?):( \{\})?$/.exec(line))) { key = unquote(match[1]); snapshots.set(key, []); section = null; }
    else if ((match = /^    (\w+):$/.exec(line))) section = match[1];
    else if ((match = /^      (\S.*?): (\S+)$/.exec(line)) && key && /^(optionalD|d)ependencies$/.test(section))
      snapshots.get(key).push([unquote(match[1]), match[2]]);
  }
  const versions = new Map(), pending = [...roots];
  while (pending.length) {
    const [name, locked] = pending.pop(), version = locked.replace(/\(.*$/, '');
    if (versions.has(name)) {
      if (versions.get(name) !== version) throw Error(`${name} is locked at both ${versions.get(name)} and ${version}`);
      continue;
    }
    const keys = [...snapshots.keys()].filter(entry => entry === `${name}@${locked}` || entry === `${name}@${version}`
      || entry.startsWith(`${name}@${version}(`));
    if (!keys.length) throw Error(`${name}@${version} is not in the workspace lockfile`);
    versions.set(name, version);
    pending.push(...snapshots.get(keys.includes(`${name}@${locked}`) ? `${name}@${locked}` : keys[0]));
  }
  return Object.fromEntries([...versions].sort(([a], [b]) => a.localeCompare(b)));
}

export function workspaceLockfile() {
  return readFileSync(join(repositoryRoot, 'pnpm-lock.yaml'), 'utf8');
}

export function workspaceStoreDir() {
  if (process.env.pnpm_config_store_dir) return process.env.pnpm_config_store_dir;
  try {
    const modules = readFileSync(join(repositoryRoot, 'node_modules/.modules.yaml'), 'utf8');
    const match = /"storeDir":\s*"([^"]+)"|^\s*storeDir:\s*(\S+)/mu.exec(modules);
    if (match) return (match[1] ?? match[2]).replace(/\/v\d+$/u, '');
  } catch {
    // Fall back to pnpm's configured store directory when .modules.yaml is absent.
  }
  return undefined;
}

function parseLockBlocks(lockText, sectionName) {
  const blocks = new Map();
  let inSection = false, currentKey = null, currentLines = [];
  const flush = () => { if (currentKey) blocks.set(currentKey, currentLines.join('\n')); };
  for (const line of lockText.split('\n')) {
    if (/^\S/.test(line)) {
      if (inSection) { flush(); break; }
      inSection = line === `${sectionName}:`;
      continue;
    }
    if (!inSection) continue;
    const match = /^  (\S.*?):( \{\})?$/.exec(line);
    if (match) {
      flush();
      currentKey = unquote(match[1]);
      currentLines = [line];
    } else if (currentKey && (line.startsWith('    ') || line === '')) {
      if (line !== '') currentLines.push(line);
    }
  }
  if (inSection) flush();
  return blocks;
}

const yamlKey = key => (/^[@\[]/.test(key) || key.includes(':') ? `'${key}'` : key);

// Synthesize an exact pnpm-lock.yaml for an isolated external consumer from
// the workspace lockfile so `--offline --frozen-lockfile` resolves every
// transitive dependency from the local pnpm store with zero registry traffic.
export function consumerLockfile(lockText, tarballFile, tarballBytes, sdkVersion, devDependencies) {
  const pkgBlocks = parseLockBlocks(lockText, 'packages');
  const snapBlocks = parseLockBlocks(lockText, 'snapshots');
  const roots = [['@anthropic-ai/sdk', sdkVersion], ...Object.entries(devDependencies)];
  const chosenSnaps = new Map();
  const chosenPkgs = new Map();
  const queue = [...roots];
  while (queue.length) {
    const [name, locked] = queue.pop();
    const version = locked.replace(/\(.*$/, '');
    const pkgKey = `${name}@${version}`;
    if (!chosenPkgs.has(pkgKey)) {
      const block = pkgBlocks.get(pkgKey);
      if (!block) throw Error(`${pkgKey} is missing from workspace packages`);
      chosenPkgs.set(pkgKey, block);
    }
    const snapKey = snapBlocks.has(`${name}@${locked}`)
      ? `${name}@${locked}`
      : [...snapBlocks.keys()].find(k => k === pkgKey || k.startsWith(`${pkgKey}(`));
    if (!snapKey) throw Error(`${pkgKey} is missing from workspace snapshots`);
    if (chosenSnaps.has(snapKey)) continue;
    const block = snapBlocks.get(snapKey);
    chosenSnaps.set(snapKey, block);
    let depSection = null;
    for (const line of block.split('\n').slice(1)) {
      const sec = /^    (\w+):$/.exec(line);
      if (sec) { depSection = sec[1]; continue; }
      const dep = /^      (\S.*?): (\S+)$/.exec(line);
      if (dep && /^(optionalD|d)ependencies$/.test(depSection ?? '')) {
        queue.push([unquote(dep[1]), dep[2]]);
      }
    }
  }
  const sdkSnapKey = [...chosenSnaps.keys()].find(k => k === `@anthropic-ai/sdk@${sdkVersion}` || k.startsWith(`@anthropic-ai/sdk@${sdkVersion}(`));
  const tarballSpec = `file:../${tarballFile}`;
  const tarballIntegrity = 'sha512-' + createHash('sha512').update(tarballBytes).digest('base64');
  const tarballPkgKey = `@awaken/managed-session-projection@${tarballSpec}`;
  const lines = [
    "lockfileVersion: '9.0'",
    '',
    'settings:',
    '  autoInstallPeers: true',
    '  excludeLinksFromLockfile: false',
    '',
    'importers:',
    '',
    '  .:',
    '    dependencies:',
    "      '@awaken/managed-session-projection':",
    `        specifier: ${tarballSpec}`,
    `        version: ${tarballSpec}`,
    '    devDependencies:',
  ];
  for (const [name, version] of Object.entries(devDependencies)) {
    const depSnapKey = [...chosenSnaps.keys()].find(k => k === `${name}@${version}` || k.startsWith(`${name}@${version}(`));
    const depVer = depSnapKey.slice(name.length + 1);
    lines.push(`      ${yamlKey(name)}:`);
    lines.push(`        specifier: ${version}`);
    lines.push(`        version: ${yamlKey(depVer)}`);
  }
  lines.push('', 'packages:', '');
  lines.push(`  ${yamlKey(tarballPkgKey)}:`);
  lines.push(`    resolution: {integrity: ${tarballIntegrity}, tarball: ${tarballSpec}}`);
  lines.push('');
  for (const key of [...chosenPkgs.keys()].sort()) {
    lines.push(chosenPkgs.get(key), '');
  }
  lines.push('snapshots:', '');
  lines.push(`  ${yamlKey(tarballPkgKey)}:`);
  lines.push('    dependencies:');
  lines.push(`      '@anthropic-ai/sdk': ${yamlKey(sdkSnapKey.slice('@anthropic-ai/sdk@'.length))}`);
  lines.push('');
  for (const key of [...chosenSnaps.keys()].sort()) {
    lines.push(chosenSnaps.get(key), '');
  }
  return lines.join('\n');
}

export function removeOwnedTemporary(root, prefix) {
  const parent = resolve(tmpdir());
  if (!resolve(root).startsWith(parent + sep) || !dirname(resolve(root)).startsWith(parent)
    || !resolve(root).slice(parent.length + 1).startsWith(prefix)) throw Error('Refusing cleanup outside the owned temporary directory');
  rmSync(root, { recursive: true, force: true });
}

export function packPortable(output, { build = true } = {}) {
  const destination = resolve(output);
  if (destination === repositoryRoot || destination.startsWith(repositoryRoot + sep)) throw Error('Package artifacts must use an output directory outside the checkout');
  if (build) {
    packageManager(['--filter', '@awaken/managed-sdk-oracle', 'exec', 'node', 'src/cli.mjs', 'check'], repositoryRoot);
    packageManager(['--filter', '@awaken/managed-sdk-oracle', 'build'], repositoryRoot);
    packageManager(['--filter', '@awaken/managed-session-projection', 'build'], repositoryRoot);
  }
  const sourcePaths = [join(packageRoot, 'src/index.ts'), join(packageRoot, 'package.json'), fileURLToPath(import.meta.url),
    ...['tsconfig.json', 'tsconfig.build.json', 'README.md', 'TESTING.md'].map(file => join(packageRoot, file)),
    join(oracleRoot, 'src/current-wire.generated.ts'), join(oracleRoot, 'src/current-types.ts'), join(oracleRoot, 'package.json'),
    ...['tsconfig.json', 'tsconfig.build.json'].map(file => join(oracleRoot, file)),
    ...['LICENSE', 'package.json', 'pnpm-lock.yaml', 'pnpm-workspace.yaml'].map(file => join(repositoryRoot, file))];
  const artifacts = portableArtifacts(JSON.parse(readFileSync(join(packageRoot, 'package.json'), 'utf8')),
    JSON.parse(readFileSync(join(oracleRoot, 'package.json'), 'utf8')).dependencies['@anthropic-ai/sdk-current'], {
      runtime: readFileSync(join(packageRoot, 'dist/index.js'), 'utf8'),
      declarations: readFileSync(join(packageRoot, 'dist/index.d.ts'), 'utf8'),
      wireRuntime: readFileSync(join(oracleRoot, 'dist/current-wire.generated.js'), 'utf8'),
      wireDeclarations: readFileSync(join(oracleRoot, 'dist/current-wire.generated.d.ts'), 'utf8'),
    }, sourceInputsSha256(sourcePaths.map(file => readFileSync(file))));
  const stage = mkdtempSync(join(tmpdir(), 'awaken-projection-pack-'));
  try {
    for (const [file, text] of Object.entries(artifacts)) { mkdirSync(dirname(join(stage, file)), { recursive: true }); writeFileSync(join(stage, file), text); }
    for (const file of ['README.md', 'TESTING.md', 'LICENSE']) writeFileSync(join(stage, file), canonicalText(readFileSync(file === 'LICENSE' ? join(repositoryRoot, file) : join(packageRoot, file), 'utf8')));
    mkdirSync(destination, { recursive: true });
    packageManager(['pack', '--pack-destination', destination], stage);
    const archive = join(destination, `awaken-managed-session-projection-${JSON.parse(artifacts['package.json']).version}.tgz`);
    writeFileSync(archive, canonicalPackageBytes(readFileSync(archive)));
    return archive;
  } finally { removeOwnedTemporary(stage, 'awaken-projection-pack-'); }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  if (process.argv.length !== 4 || process.argv[2] !== '--out-dir') throw Error('usage: pack-portable.mjs --out-dir <directory outside checkout>');
  console.log(packPortable(process.argv[3]));
}
