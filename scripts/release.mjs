#!/usr/bin/env node
// scripts/release.mjs
// One-command local Tauri release build + daemon/sidecar staging + latest.json generator.
//
// Usage: npm run app:build [-- --notes "What changed"] [--unsigned] [-- <extra tauri/cargo args>]
// Signing key: $TAURI_SIGNING_PRIVATE_KEY, or ~/.tauri/truongclips.key (`npx tauri signer generate`).

import { execFileSync, spawnSync } from 'node:child_process';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const APP_SLUG = 'truongclips';
const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const args = process.argv.slice(2);

function extractFlag(argv, longName, shortName, removeFromArgv = false) {
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--') break;
    if (a === longName || (shortName && a === shortName)) {
      const val = argv[i + 1] ?? '';
      if (removeFromArgv) argv.splice(i, 2);
      return val;
    }
    if (a.startsWith(`${longName}=`)) {
      const val = a.slice(longName.length + 1);
      if (removeFromArgv) argv.splice(i, 1);
      return val;
    }
  }
  return null;
}

function consumeBoolFlag(argv, name) {
  const idx = argv.indexOf(name);
  const sepIdx = argv.indexOf('--');
  if (idx !== -1 && (sepIdx === -1 || idx < sepIdx)) {
    argv.splice(idx, 1);
    return true;
  }
  return false;
}

const unsigned = consumeBoolFlag(args, '--unsigned');
const notes = extractFlag(args, '--notes', null, true) ?? '';
const conf = JSON.parse(readFileSync(join(root, 'src-tauri', 'tauri.conf.json'), 'utf8'));
const cfgRaw = extractFlag(args, '--config', '-c', false);
let override = {};
if (cfgRaw) {
  const cfgArg = cfgRaw.trim();
  override = cfgArg.startsWith('{')
    ? JSON.parse(cfgArg)
    : existsSync(resolve(root, cfgArg))
      ? JSON.parse(readFileSync(resolve(root, cfgArg), 'utf8'))
      : {};
}
const version = override.version ?? conf.version;
const endpoint =
  override.plugins?.updater?.endpoints?.[0] ?? conf.plugins?.updater?.endpoints?.[0] ?? '';
const targetTriple = extractFlag(args, '--target', '-t', false);
const explicitBundles = extractFlag(args, '--bundles', '-b', false);

const isMac = targetTriple ? targetTriple.includes('darwin') : process.platform === 'darwin';
const isWin = targetTriple ? targetTriple.includes('windows') : process.platform === 'win32';
if (!isMac && !isWin) {
  console.error(`[release] Unsupported release target platform: ${targetTriple || process.platform}`);
  process.exit(1);
}

// Guard against silently bundling host-arch sidecars when cross-compiling with `--target`.
if (targetTriple) {
  const hostIsMac = process.platform === 'darwin';
  const hostIsWin = process.platform === 'win32';
  const hostArch = process.arch === 'arm64' ? 'aarch64' : 'x86_64';
  const targetArch = targetTriple.startsWith('aarch64') ? 'aarch64' : 'x86_64';
  if ((isMac !== hostIsMac) || (isWin !== hostIsWin) || targetArch !== hostArch) {
    console.error(
      `[release] Cross-target builds (${targetTriple}) require matching target FFmpeg/FFprobe sidecars. Build natively on ${isMac ? 'macOS arm64' : 'Windows x64'}.`,
    );
    process.exit(1);
  }
}

const env = { ...process.env };
if (!unsigned) {
  if (!env.TAURI_SIGNING_PRIVATE_KEY && !env.TAURI_SIGNING_PRIVATE_KEY_PATH) {
    const keyFile = join(homedir(), '.tauri', `${APP_SLUG}.key`);
    if (!existsSync(keyFile)) {
      console.error(
        `[release] No signing key. Run: npx tauri signer generate -w ~/.tauri/${APP_SLUG}.key (or pass --unsigned for a local unsigned build).`,
      );
      process.exit(1);
    }
    env.TAURI_SIGNING_PRIVATE_KEY = readFileSync(keyFile, 'utf8').replace(/^\uFEFF/, '').trim();
  }
  env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ??= '';
}

// 1. Build & stage headless daemon + bundled FFmpeg/FFprobe sidecars
console.log('[release] Building truongclips-daemon and staging bundled sidecars...');
const daemonArgs = ['build', '--release', '--locked', '-p', 'truongclips-daemon'];
if (targetTriple) daemonArgs.push('--target', targetTriple);
execFileSync('cargo', daemonArgs, { cwd: root, env, stdio: 'inherit' });
execFileSync(process.execPath, [join(root, 'scripts', 'fetch-sidecars.mjs')], {
  cwd: root,
  env,
  stdio: 'inherit',
});

const binDir = join(root, 'src-tauri', 'resources', 'bin');
mkdirSync(binDir, { recursive: true });
const daemonName = isWin ? 'truongclips-daemon.exe' : 'truongclips-daemon';
const builtDaemon = targetTriple
  ? join(root, 'target', targetTriple, 'release', daemonName)
  : join(root, 'target', 'release', daemonName);
const stagedDaemon = join(binDir, daemonName);
copyFileSync(builtDaemon, stagedDaemon);
if (isMac) {
  chmodSync(stagedDaemon, 0o755);
  try {
    execFileSync('xattr', ['-cr', stagedDaemon], { stdio: 'inherit' });
  } catch {
    // best-effort
  }
  execFileSync(
    'codesign',
    ['--force', '--sign', '-', '--entitlements', join(root, 'src-tauri', 'Entitlements.plist'), stagedDaemon],
    { stdio: 'inherit' },
  );
}

// 2. Build Tauri bundle (avoiding duplicate `--` when caller already passes Cargo args)
const tauriCli = join(root, 'node_modules', '@tauri-apps', 'cli', 'tauri.js');
const forwardedArgs = [...args];
const sepIdx = forwardedArgs.indexOf('--');
if (sepIdx !== -1) {
  if (!forwardedArgs.slice(sepIdx + 1).includes('--locked')) {
    forwardedArgs.splice(sepIdx + 1, 0, '--locked');
  }
} else {
  forwardedArgs.push('--', '--locked');
}

const buildArgs = [
  tauriCli,
  'build',
  ...(explicitBundles ? [] : ['--bundles', isMac ? 'app,dmg' : 'nsis']),
  '--config',
  JSON.stringify({ bundle: { createUpdaterArtifacts: !unsigned } }),
  ...forwardedArgs,
];
const build = spawnSync(process.execPath, buildArgs, { cwd: root, env, stdio: 'inherit' });
if (build.status !== 0) process.exit(build.status ?? 1);

const bundleCandidates = targetTriple
  ? [
      join(root, 'target', targetTriple, 'release', 'bundle'),
      join(root, 'src-tauri', 'target', targetTriple, 'release', 'bundle'),
    ]
  : [join(root, 'target', 'release', 'bundle'), join(root, 'src-tauri', 'target', 'release', 'bundle')];
const bundleDir = bundleCandidates.find((dir) => existsSync(dir)) ?? bundleCandidates[0];

if (isMac) {
  const appBundle = join(bundleDir, 'macos', 'TruongClips.app');
  if (existsSync(appBundle)) {
    execFileSync('codesign', ['--verify', '--deep', '--strict', '--verbose=2', appBundle], {
      stdio: 'inherit',
    });
  }
}

if (unsigned) {
  console.log(`\n[release] Unsigned local build complete under ${bundleDir}`);
  process.exit(0);
}

const archKey = targetTriple
  ? targetTriple.startsWith('aarch64')
    ? 'aarch64'
    : 'x86_64'
  : process.arch === 'arm64'
    ? 'aarch64'
    : 'x86_64';
const platKey = `${isMac ? 'darwin' : 'windows'}-${archKey}`;
const artifactDir = join(bundleDir, isMac ? 'macos' : 'nsis');
const suffix = isMac ? '.app.tar.gz' : '-setup.exe';
const file = existsSync(artifactDir)
  ? readdirSync(artifactDir)
      .filter((f) => f.endsWith(suffix))
      .sort((a, b) => statSync(join(artifactDir, b)).mtimeMs - statSync(join(artifactDir, a)).mtimeMs)[0]
  : null;

if (!file || !existsSync(join(artifactDir, `${file}.sig`))) {
  console.error(
    `[release] Expected signed updater artifact (*${suffix} + .sig) missing in ${artifactDir}`,
  );
  process.exit(1);
}

const releaseAssetName = isMac ? 'TruongClips-macOS.app.tar.gz' : 'TruongClips-Windows-Setup.exe';
const signature = readFileSync(join(artifactDir, `${file}.sig`), 'utf8').trim();
if (!signature) {
  console.error(`[release] Empty updater signature in ${join(artifactDir, `${file}.sig`)}`);
  process.exit(1);
}

const outDir = join(bundleDir, 'release-assets');
mkdirSync(outDir, { recursive: true });
copyFileSync(join(artifactDir, file), join(outDir, releaseAssetName));
if (isMac) {
  const dmgDir = join(bundleDir, 'dmg');
  const dmg = existsSync(dmgDir)
    ? readdirSync(dmgDir)
        .filter((f) => f.endsWith('.dmg'))
        .sort((a, b) => statSync(join(dmgDir, b)).mtimeMs - statSync(join(dmgDir, a)).mtimeMs)[0]
    : null;
  if (dmg) {
    copyFileSync(join(dmgDir, dmg), join(outDir, 'TruongClips-macOS.dmg'));
  }
}

const baseUrl = endpoint
  .replace(/\/latest\.json$/, '')
  .replace(/\/latest\/download$/, `/download/v${version}`);
const manifest = {
  version,
  notes,
  pub_date: new Date().toISOString(),
  platforms: { [platKey]: { signature, url: `${baseUrl}/${releaseAssetName}` } },
};
writeFileSync(join(outDir, 'latest.json'), JSON.stringify(manifest, null, 2));
console.log(`\n[release] Staged release assets & latest.json for v${version} (${platKey}) in ${outDir}`);
