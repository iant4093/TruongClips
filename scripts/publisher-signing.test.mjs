import assert from 'node:assert/strict';
import { test } from 'node:test';
import { publisherSettings } from './publisher-signing.mjs';

test('Windows opt-in requires the selected certificate and public timestamp service', () => {
  assert.throws(() => publisherSettings('win32', {}), /THUMBPRINT/);
  const opts = { TRUONGCLIPS_WINDOWS_THUMBPRINT: 'ab '.repeat(20) };
  assert.throws(() => publisherSettings('win32', opts), /TIMESTAMP/);
  const settings = publisherSettings('win32', {
    ...opts,
    TRUONGCLIPS_TIMESTAMP_URL: 'https://timestamp.example.org/service',
  });
  assert.deepEqual(settings.bundle.windows, {
    digestAlgorithm: 'sha256',
    certificateThumbprint: 'AB'.repeat(20),
    timestampUrl: 'https://timestamp.example.org/service',
    tsp: true,
  });
  assert.deepEqual(settings.environment, {});
  assert.throws(
    () =>
      publisherSettings('win32', {
        ...opts,
        TRUONGCLIPS_TIMESTAMP_URL: 'https://timestamp.example.org/service?key=test',
      }),
    /public timestamp/,
  );
});

test('Developer ID and notarization must be configured together', () => {
  const base = { APPLE_SIGNING_IDENTITY: 'Developer ID Application: Fixture (A123456789)' };
  assert.throws(() => publisherSettings('darwin', { APPLE_SIGNING_IDENTITY: '-' }), /Developer ID/);
  assert.throws(() => publisherSettings('darwin', base), /notarization/);
  const account = {
    APPLE_ID: 'fixture@example.org',
    APPLE_PASSWORD: 'test-only',
    APPLE_TEAM_ID: 'A123456789',
  };
  assert.throws(
    () => publisherSettings('darwin', { ...base, ...account, APPLE_TEAM_ID: 'B123456789' }),
    /do not match/,
  );
  const settings = publisherSettings('darwin', { ...base, ...account });
  assert.deepEqual(settings.bundle.macOS, { signingIdentity: base.APPLE_SIGNING_IDENTITY });
  assert.deepEqual(settings.environment, account);
  const key = {
    APPLE_API_KEY: 'example',
    APPLE_API_KEY_PATH: '/private/example',
    APPLE_API_ISSUER: 'fixture',
  };
  const byKey = publisherSettings('darwin', { ...base, ...key, ...account });
  assert.deepEqual(byKey.environment, key);
  assert.equal(JSON.stringify(byKey.bundle).includes('example'), false);
});
