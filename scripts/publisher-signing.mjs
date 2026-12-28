// Optional local publisher signing. The shared updater workflow uses its
// existing signature verification and does not turn this on automatically.
import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import { lstatSync } from 'node:fs';

export const appleKeys = [
  'APPLE_API_ISSUER',
  'APPLE_API_KEY',
  'APPLE_API_KEY_PATH',
  'APPLE_ID',
  'APPLE_PASSWORD',
  'APPLE_TEAM_ID',
  'APPLE_SIGNING_IDENTITY',
  'APPLE_CERTIFICATE',
  'APPLE_CERTIFICATE_PASSWORD',
];

export function publisherSettings(platform, env) {
  if (platform === 'win32') {
    const thumbprint = env.TRUONGCLIPS_WINDOWS_THUMBPRINT?.replaceAll(' ', '').toUpperCase();
    if (!/^[A-F0-9]{40}$/.test(thumbprint ?? ''))
      throw Error(
        'Set TRUONGCLIPS_WINDOWS_THUMBPRINT to a code-signing certificate in the current user store.',
      );
    const timestampUrl = env.TRUONGCLIPS_TIMESTAMP_URL;
    if (!timestampUrl || !/^https?:\/\//i.test(timestampUrl))
      throw Error('Set TRUONGCLIPS_TIMESTAMP_URL to the issuer’s RFC 3161 timestamp service.');
    const url = new URL(timestampUrl);
    if (url.username || url.password || url.search || url.hash)
      throw Error('Use a public timestamp URL without credentials or query parameters.');
    return {
      bundle: {
        windows: {
          certificateThumbprint: thumbprint,
          digestAlgorithm: 'sha256',
          timestampUrl: url.href,
          tsp: true,
        },
      },
      environment: {},
    };
  }
  if (platform !== 'darwin') throw Error('Publisher signing requires a Mac or Windows build host.');
  const identity = env.APPLE_SIGNING_IDENTITY;
  const team = identity?.match(/^Developer ID Application: .+ \(([A-Z0-9]{10})\)$/)?.[1];
  if (!team)
    throw Error(
      'Select an installed Developer ID Application certificate with APPLE_SIGNING_IDENTITY.',
    );
  const keys = [
    ['APPLE_API_ISSUER', 'APPLE_API_KEY', 'APPLE_API_KEY_PATH'],
    ['APPLE_ID', 'APPLE_PASSWORD', 'APPLE_TEAM_ID'],
  ].find((group) => group.every((k) => env[k]));
  if (!keys) throw Error('Provide Apple notarization credentials in the signing environment.');
  if (keys.includes('APPLE_TEAM_ID') && env.APPLE_TEAM_ID !== team)
    throw Error('Apple team and signing identity do not match.');
  return {
    bundle: { macOS: { signingIdentity: identity } },
    environment: Object.fromEntries(keys.map((k) => [k, env[k]])),
    team,
  };
}

function verifyWindows(file, thumbprint, env) {
  execFileSync('signtool.exe', ['verify', '/pa', '/tw', file], { env, stdio: 'inherit' });
  execFileSync(
    'powershell.exe',
    [
      '-NoProfile',
      '-NonInteractive',
      '-Command',
      '$s=Get-AuthenticodeSignature -LiteralPath $env:TC_SIGNED_FILE; if($s.Status -ne "Valid" -or $s.SignerCertificate.Thumbprint -ne $env:TC_SIGNER -or !$s.TimeStamperCertificate){exit 1}',
    ],
    { env: { ...env, TC_SIGNED_FILE: file, TC_SIGNER: thumbprint }, stdio: 'inherit' },
  );
}

export function signStagedBinaries(publisher, root, env) {
  const dir = join(root, 'src-tauri'),
    bin = join(dir, 'resources', 'bin');
  const opts = { env, stdio: 'inherit' };
  const win = publisher.bundle.windows;
  if (win) {
    const daemon = join(bin, 'truongclips-daemon.exe');
    execFileSync(
      'signtool.exe',
      [
        'sign',
        '/sha1',
        win.certificateThumbprint,
        '/fd',
        'SHA256',
        '/tr',
        win.timestampUrl,
        '/td',
        'SHA256',
        daemon,
      ],
      opts,
    );
    verifyWindows(daemon, win.certificateThumbprint, env);
    return;
  }
  // Nested code first. Preserve camera and microphone entitlements on
  // the helpers that access the devices.
  for (const name of [
    'libonnxruntime.dylib',
    'sherpa-onnx-offline',
    'whisper-cli',
    'ffmpeg',
    'ffprobe',
    'truongclips-daemon',
  ]) {
    const file = join(bin, name);
    if (!lstatSync(file).isFile()) throw Error('Missing regular sidecar ' + name);
    const args = [
      '--force',
      '--sign',
      publisher.bundle.macOS.signingIdentity,
      '--timestamp',
      '--options',
      'runtime',
    ];
    if (name === 'ffmpeg') args.push('--entitlements', join(dir, 'CameraEntitlements.plist'));
    if (name === 'truongclips-daemon')
      args.push(
        '--identifier',
        'com.truong.clips.daemon',
        '--entitlements',
        join(dir, 'Entitlements.plist'),
      );
    execFileSync('codesign', [...args, file], opts);
    execFileSync('codesign', ['--verify', '--strict', file], opts);
  }
}

export function verifyPublisher(publisher, bundleDir, artifact, env) {
  const win = publisher.bundle.windows;
  if (win) {
    verifyWindows(join(bundleDir, '..', 'truongclips.exe'), win.certificateThumbprint, env);
    verifyWindows(artifact, win.certificateThumbprint, env);
    return;
  }
  const app = join(bundleDir, 'macos', 'TruongClips.app');
  const opts = { env, stdio: 'inherit' };
  execFileSync(
    'codesign',
    [
      '--verify',
      '--strict',
      '--deep',
      '-R',
      '=anchor apple generic and certificate leaf[subject.OU] = "' + publisher.team + '"',
      app,
    ],
    opts,
  );
  execFileSync('xcrun', ['stapler', 'validate', app], opts);
  execFileSync('spctl', ['--assess', '--type', 'execute', '--verbose=2', app], opts);
}
