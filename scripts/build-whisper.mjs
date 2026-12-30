#!/usr/bin/env node
// scripts/build-whisper.mjs
// Builds `whisper-cli` (whisper.cpp) from a pinned release and stages it into
// src-tauri/resources/bin/ so offline captions work without any extra install.
// whisper.cpp publishes no ready-made macOS command-line binary, so both platforms build from
// source: a single static executable (no DLLs, no OpenMP runtime, static MSVC runtime on Windows),
// AVX2 + Vulkan GPU (when Vulkan SDK is installed) on Windows x64, Metal GPU on Apple Silicon.

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { cpus, tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const WHISPER_REPO = 'https://github.com/ggml-org/whisper.cpp';
const WHISPER_TAG = 'v1.9.6';
// Commit the tag points to; the build stops if the clone does not match.
const WHISPER_COMMIT = '96ec4d9823e9d0211944172da35f9f29134af990';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const targetDir = join(root, 'src-tauri', 'resources', 'bin');
const isWin = process.platform === 'win32';
const isMac = process.platform === 'darwin';
const useVulkan = isWin && Boolean(process.env.VULKAN_SDK);
const exeName = isWin ? 'whisper-cli.exe' : 'whisper-cli';
const dest = join(targetDir, exeName);
// Kept outside resources/bin so it is not bundled into the app.
const marker = join(root, 'target', 'whisper-cli-version');
const voiceSource = join(root, 'scripts', 'whisper-voice.cpp');
const voicePatch = readFileSync(join(root, 'scripts', 'whisper-voice.patch'), 'utf8').replaceAll(
  '\r\n',
  '\n',
);
const voiceRevision = createHash('sha256')
  .update(voicePatch)
  .update(readFileSync(voiceSource))
  .update(readFileSync(fileURLToPath(import.meta.url)))
  .digest('hex');
const markerValue = `${WHISPER_COMMIT}${useVulkan ? '+vulkan' : ''}-${voiceRevision}`;

if (!isWin && !isMac) {
  console.log(`[whisper] Skipping on unsupported platform: ${process.platform}`);
  process.exit(0);
}

mkdirSync(targetDir, { recursive: true });
if (
  existsSync(dest) &&
  existsSync(marker) &&
  readFileSync(marker, 'utf8').trim() === markerValue &&
  !process.argv.includes('--force')
) {
  console.log(
    `[whisper] Already staged: ${dest} (${WHISPER_TAG}${useVulkan ? ', Vulkan GPU' : ''})`,
  );
  process.exit(0);
}

// Local builds without CMake still work (captions just stay unavailable); CI passes --required.
try {
  execFileSync('cmake', ['--version'], { stdio: 'ignore' });
} catch {
  if (process.argv.includes('--required')) {
    throw new Error('CMake is required to build whisper-cli');
  }
  console.warn('[whisper] CMake not found; skipping whisper-cli (offline captions unavailable).');
  process.exit(0);
}

const work = mkdtempSync(join(tmpdir(), 'truongclips-whisper-'));
const run = (cmd, args, opts = {}) => execFileSync(cmd, args, { stdio: 'inherit', ...opts });

function findFile(dir, name) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    if (entry.isSymbolicLink()) continue;
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      const hit = findFile(full, name);
      if (hit) return hit;
    } else if (entry.isFile() && entry.name === name) {
      return full;
    }
  }
  return null;
}

try {
  const src = join(work, 'src');
  const build = join(work, 'build');
  run('git', [
    '-c',
    'advice.detachedHead=false',
    '-c',
    'core.autocrlf=false',
    'clone',
    '--depth',
    '1',
    '--branch',
    WHISPER_TAG,
    WHISPER_REPO,
    src,
  ]);
  const head = execFileSync('git', ['-C', src, 'rev-parse', 'HEAD'], { encoding: 'utf8' }).trim();
  if (head !== WHISPER_COMMIT) {
    throw new Error(`whisper.cpp ${WHISPER_TAG} is at ${head}, expected ${WHISPER_COMMIT}`);
  }

  if (isWin) {
    // Only voice helpers opt into smaller scratch reservations and sleeping
    // on the final GPU fence. Apply against the verified, pinned source.
    // A patch conflict must stop the build instead of shipping a partial fix.
    execFileSync(
      'git',
      ['-c', 'core.autocrlf=false', '-C', src, 'apply', '--whitespace=error-all', '-'],
      {
        input: voicePatch,
        stdio: ['pipe', 'inherit', 'inherit'],
      },
    );
  }

  // One static runtime for captions and the private, in-memory voice pipe.
  const cli = join(src, 'examples', 'cli');
  copyFileSync(voiceSource, join(cli, 'whisper-voice.cpp'));
  writeFileSync(
    join(cli, 'CMakeLists.txt'),
    `
# Preserve the upstream CLI as the entry point for every normal invocation.
set_source_files_properties(cli.cpp PROPERTIES COMPILE_DEFINITIONS "main=tc_caption_main")
target_sources(whisper-cli PRIVATE whisper-voice.cpp)
target_compile_features(whisper-cli PRIVATE cxx_std_17)
if(WIN32 AND GGML_VULKAN)
    target_compile_definitions(whisper-cli PRIVATE TC_VULKAN)
    target_link_libraries(whisper-cli PRIVATE dxgi user32)
endif()
`,
    { flag: 'a' },
  );

  const common = [
    '-DCMAKE_BUILD_TYPE=Release',
    '-DBUILD_SHARED_LIBS=OFF',
    '-DWHISPER_BUILD_EXAMPLES=ON',
    '-DWHISPER_BUILD_TESTS=OFF',
    '-DWHISPER_BUILD_SERVER=OFF',
    '-DWHISPER_SDL2=OFF',
    '-DWHISPER_CURL=OFF',
    '-DGGML_NATIVE=OFF',
    '-DGGML_OPENMP=OFF',
  ];
  const platformFlags = isWin
    ? [
        '-DGGML_AVX=ON',
        '-DGGML_AVX2=ON',
        '-DGGML_FMA=ON',
        '-DGGML_F16C=ON',
        ...(useVulkan ? ['-DGGML_VULKAN=ON', '-DCMAKE_C_FLAGS=/FS', '-DCMAKE_CXX_FLAGS=/FS'] : []),
        '-DCMAKE_POLICY_DEFAULT_CMP0091=NEW',
        '-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded',
      ]
    : ['-DGGML_METAL=ON', '-DGGML_METAL_EMBED_LIBRARY=ON', '-DCMAKE_OSX_ARCHITECTURES=arm64'];
  if (isWin) {
    console.log(
      `[whisper] Windows build backend: ${useVulkan ? `Vulkan GPU (${process.env.VULKAN_SDK}) + AVX2 CPU fallback` : 'AVX2 CPU'}`,
    );
  }
  run('cmake', ['-S', src, '-B', build, ...common, ...platformFlags]);
  run('cmake', [
    '--build',
    build,
    '--config',
    'Release',
    '--target',
    'whisper-cli',
    '--parallel',
    String(Math.max(2, cpus().length)),
  ]);

  const built = findFile(build, exeName);
  if (!built) throw new Error(`Build finished but ${exeName} was not found`);
  if (isMac) {
    chmodSync(built, 0o755);
    run('codesign', ['--force', '--sign', '-', built]);
  }
  // Exercise both entry points before caching the executable. The pinned
  // source ships a tiny, weightless model for protocol tests on CI.
  execFileSync(built, ['--help'], { stdio: 'ignore' });
  const word = (n) => {
    const b = Buffer.alloc(4);
    b.writeUInt32LE(n);
    return b;
  };
  const model = Buffer.from(join(src, 'models', 'for-tests-ggml-tiny.en.bin'));
  const hello = execFileSync(built, ['--truongclips-voice-v1'], {
    input: Buffer.concat([word(2), word(model.length), model, word(0)]),
    env: { ...process.env, TRUONGCLIPS_VOICE: '1', GGML_DISABLE_VULKAN: '1' },
    timeout: 30_000,
    stdio: ['pipe', 'pipe', 'ignore'],
  });
  if (!hello.equals(Buffer.concat([word(8), Buffer.from('TCV1:cpu')]))) {
    throw new Error('Unexpected reply from bundled voice helper');
  }

  const tmpDest = `${dest}.${process.pid}.tmp`;
  copyFileSync(built, tmpDest);
  if (!isWin) chmodSync(tmpDest, 0o755);
  renameSync(tmpDest, dest);
  mkdirSync(dirname(marker), { recursive: true });
  writeFileSync(marker, `${markerValue}\n`);
  console.log(`[whisper] Staged ${dest} (${WHISPER_TAG}${useVulkan ? ', Vulkan GPU' : ''})`);
} finally {
  rmSync(work, { recursive: true, force: true });
}
