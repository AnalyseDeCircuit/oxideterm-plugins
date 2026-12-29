import assert from 'node:assert/strict';
import fs from 'node:fs';

const read = name => JSON.parse(fs.readFileSync(new URL('../' + name, import.meta.url)));
const manifest = read('plugin.json');
const locales = read('locales.json');
const keys = obj => Object.keys(obj).sort();

function checkTranslations(dict) {
  assert.deepEqual(keys(dict), keys(locales));
  for (const [locale, entries] of Object.entries(dict)) {
    assert.deepEqual(keys(entries), keys(dict.en), locale);
    for (const [key, text] of Object.entries(entries)) {
      assert.ok(typeof text === 'string' && text.trim(), locale + ': ' + key);
      assert.equal(text, locales[locale][key], locale + ': ' + key);
    }
  }
}

assert.equal(manifest.id, 'com.oxideterm.mysql');
assert.equal(manifest.name, 'MySQL / MariaDB');
fs.accessSync(new URL('../' + manifest.runtime.entry, import.meta.url), fs.constants.X_OK);
assert.equal(manifest.license, 'MIT');
assert.equal(manifest.engines.oxideterm, '>=2.7.0-beta.3');
assert.deepEqual(manifest.runtime, { kind: 'process', entry: 'bin/oxideterm-mysql' });
assert.deepEqual(manifest.permissions.capabilities, [
  'ui.write', 'credentials.raw.read', 'network.ssh.stream', 'sessions.read', 'connections.control',
]);
assert.ok(locales.en && locales['zh-CN']);
checkTranslations(locales);
assert.ok(locales.en['db.filter_objects']);
const connections = manifest.contributes.connections;
assert.deepEqual(connections.map(c => c.id), ['mysql']);
const [connection] = connections;
const { form, id } = connection;
assert.equal(connection.title, manifest.name);
assert.equal(connection.icon, 'database');
assert.equal(connection.badge, 'MYSQL');
assert.equal(connection.category, 'database', id);
assert.ok(connection.supportsReconnect && connection.keepAliveInSidebar);
assert.equal(form.componentVersion, 1);
assert.equal(form.kind, 'form');
checkTranslations(form.translations);
const fields = new Map();
function visit(controls) {
  for (const c of controls) {
    if (!['card', 'columns'].includes(c.kind)) {
      assert.ok(c.id && !fields.has(c.id) && !c.id.includes('/'), c.id);
      fields.set(c.id, c);
    }
    for (const ref of [c.label, c.placeholder, ...(c.options ?? []).map(o => o.label)]) {
      if (ref?.startsWith('@')) assert.ok(form.translations.en[ref.slice(1)], ref);
    }
    if (c.children) visit(c.children);
  }
}
visit(form.controls);
for (const [key, kind, value] of [
  ['host', 'text', 'localhost'], ['port', 'number', 3306],
  ['ssh_connection_id', 'select', ''],
  ['database', 'text', undefined], ['username', 'text', 'root'],
  ['password', 'password'], ['tls_mode', 'select', 'preferred'],
  ['advanced', 'collapsible'], ['connect_timeout', 'number', 10],
  ['read_only', 'switch', false], ['ca_pem', 'codeEditor'],
]) {
  assert.equal(fields.get(key)?.kind, kind, key);
  assert.equal(fields.get(key).value, value, key);
}
assert.equal(fields.get('ca_pem').size, 'compact');
const tunnel = fields.get('ssh_connection_id');
assert.equal(tunnel.label, '@db.ssh_tunnel');
assert.equal(tunnel.optionsSource, 'sshConnections');
assert.deepEqual(tunnel.options, [{ value: '', label: '@db.direct' }]);
assert.deepEqual(fields.get('tls_mode').options.map(o => o.value),
  ['false', 'preferred', 'skip-verify', 'true']);
console.log('MySQL / MariaDB manifest, connection form and locale dictionaries checked.');
