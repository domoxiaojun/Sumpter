import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
const root = new URL('../../', import.meta.url);
const text = path => readFileSync(new URL(path, root), 'utf8');
const json = path => JSON.parse(text(path));

test('workspace, WebUI and changelog share one release version', () => {
  const version = text('Cargo.toml').match(/\[workspace\.package\][\s\S]*?\nversion = "([^"]+)"/)[1];
  assert.equal(json('platforms/linux/webui/package.json').version, version);
  const lock = json('platforms/linux/webui/package-lock.json');
  assert.equal(lock.version, version);
  assert.equal(lock.packages[''].version, version);
  assert.ok(text('CHANGELOG.md').includes(`## [${version}]`));
  assert.ok(text('.github/workflows/release.yml').includes('test -f CHANGELOG.md'));
});
test('safe configuration examples stay equivalent across platforms', () => {
  const config = json('config.example.json');
  assert.equal(config.schemaVersion, 7);
  assert.equal(config.listener.authToken, '');
  assert.equal(config.listener.host, '127.0.0.1');
  assert.ok(config.endpoints.length > 0);
  for (const endpoint of config.endpoints) {
    assert.equal(endpoint.enabled, false);
    assert.ok(new URL(endpoint.baseURL).hostname.endsWith('.invalid'));
    assert.ok(!endpoint.apiKey || /example|placeholder|replace|invalid/i.test(endpoint.apiKey));
  }
  for (const platform of ['linux', 'macos']) assert.deepEqual(json(`platforms/${platform}/config.example.json`), config);
});
test('shared crates do not depend on platform crates and obsolete workflows stay removed', () => {
  for (const name of ['core', 'runtime', 'engine', 'admin']) {
    assert.doesNotMatch(text(`crates/sumpter-${name}/Cargo.toml`), /sumpter-(?:linux|macos)-adapter|sumpterd-(?:linux|macos)/);
  }
  for (const name of ['ci', 'release', 'container']) {
    assert.equal(existsSync(new URL(`platforms/linux/.github/workflows/${name}.yml`, root)), false);
  }
});
test('product version mentions stay in sync across docs', () => {
  // 这些文件的版本号在标记块之外，由人工维护；发版时逐一手改容易漏。
  const version = text('Cargo.toml').match(/\[workspace\.package\][\s\S]*?\nversion = "([^"]+)"/)[1];
  for (const path of ['README.md', 'USAGE.md', 'platforms/linux/USAGE.md', 'platforms/linux/README.md', 'docs/README.md', 'platforms/linux/DOCKER.md', 'platforms/macos/app/UPDATE.md']) {
    assert.ok(text(path).includes(version), `${path} 未包含当前版本 ${version}`);
  }
});
test('shared onboarding facts stay in both USAGE files', () => {
  // 两份 USAGE 只在标记块内由工具同步，其余正文各自维护；这里按主题守住共同行为，
  // 避免只更新一侧（历史上 randomSticky、Live 选路与 Gemini wrapper 就只写了一侧）。
  const topics = [
    'randomSticky', 'roundRobinSticky', 'failoverTimeoutSeconds', 'passThroughRetryDelay', 'retryRateLimitUntilAvailable',
    'no_live_provider', 'X-Sumpter-Workspace', 'GOOGLE_GEMINI_BASE_URL', 'overrides',
  ];
  for (const path of ['USAGE.md', 'platforms/linux/USAGE.md']) {
    const document = text(path);
    for (const topic of topics) {
      assert.ok(document.includes(topic), `${path} 缺少共同主题: ${topic}`);
    }
  }
});
test('macOS build paths select a complete Xcode toolchain', () => {
  const selector = text('platforms/macos/app/select-xcode.sh');
  assert.match(selector, /Xcode\*\.app/);
  assert.match(selector, /CommandLineTools/);
  assert.doesNotMatch(selector, /required_version|required_build|required_sdk/);
  for (const workflow of ['.github/workflows/ci.yml', '.github/workflows/release.yml']) {
    assert.match(text(workflow), /runs-on: macos-26/);
    assert.match(text(workflow), /select-xcode\.sh/);
  }
});

test('admin secret and reload documentation matches the protected wire contract', () => {
  const docs = text('platforms/linux/specs/admin-api.md');
  assert.match(docs, /endpoint-secret[^\n]*明文 Provider API Key/);
  assert.match(docs, /Cache-Control: no-store/);
  assert.ok(!docs.includes('入口密钥摘要'));
  assert.ok(docs.includes('`POST /admin/api/reload`'));
  assert.ok(!docs.includes('`POST /reload`'));
  const source = text('adapters/linux/sumpter-linux-adapter/src/admin_config.rs');
  assert.match(source, /"apiKey": endpoint.api_key/);
  assert.match(source, /HeaderValue::from_static\("no-store"\)/);
});
