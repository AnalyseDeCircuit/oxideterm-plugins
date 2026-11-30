import assert from 'node:assert/strict';
import test from 'node:test';
import { listingLabels } from './listing-labels.mjs';

test('published identity and submitted release are independent of issue closure', () => {
  const catalog = new Map([['org.demo', { id: 'org.demo', version: '2.0.0' }]]);
  const versions = () => new Set(['1.0.0', '2.0.0']);
  function labels(type, id, version) {
    const issue = { title: '[Plugin] Demo', state: 'closed', body: [
      '### Request type / 申请类型', type,
      '### Plugin ID / 插件 ID', '`' + id + '`',
      '### Submitted version / 提交版本', version,
    ].join('\n\n') };
    return listingLabels(issue, catalog, versions);
  }
  assert.deepEqual(labels('New listing / 首次收录', 'org.absent', '1.0.0'), ['catalog: not listed']);
  assert.deepEqual(labels('Version update / 版本更新', 'org.demo', '`1.0.0`'), ['catalog: listed']);
  assert.deepEqual(labels('Version update / 版本更新', 'org.demo', '3.0.0'), ['catalog: listed', 'catalog: version missing']);
  assert.deepEqual(labels('Metadata-only update / 仅更新展示信息', 'org.demo', '2.0.0'), ['catalog: listed']);
  assert.deepEqual(listingLabels({ title: '[Bug] Crash', body: '### Plugin ID / 插件 ID\n\norg.demo' }, catalog, versions), []);
});
