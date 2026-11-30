import fs from 'node:fs';
import { sectionsIn } from './issue-quality.mjs';

const labels = {
  'catalog: listed': ['1a7f37', 'The plugin ID is in the published v2 marketplace.'],
  'catalog: not listed': ['d4c5f9', 'The plugin ID is not in the published v2 marketplace.'],
  'catalog: version missing': ['fbca04', 'This update requests a version not in the published release history.'],
};

const unquote = value => (value ?? '').trim().replace(/^`([^`\n]+)`$/, '$1');

export function listingLabels(issue, catalog, versionsOf) {
  const fields = sectionsIn(issue.body || '');
  const type = fields.get('request type / 申请类型')?.trim();
  if (!/^\[plugin\]/i.test(issue.title) && !['New listing / 首次收录', 'Version update / 版本更新', 'Metadata-only update / 仅更新展示信息'].includes(type)) return [];
  const id = unquote(fields.get('plugin id / 插件 id'));
  if (!/^[a-z0-9][a-z0-9.-]*$/.test(id)) return [];
  const plugin = catalog.get(id);
  if (!plugin) return ['catalog: not listed'];
  const wanted = ['catalog: listed'];
  const version = unquote(fields.get('submitted version / 提交版本'));
  if (type === 'Version update / 版本更新' && version && !versionsOf(plugin).has(version)) {
    wanted.push('catalog: version missing');
  }
  return wanted;
}

export async function syncListingLabels({ github, context }) {
  const api = github.rest.issues;
  const repo = context.repo;
  const root = new URL('../registry/v2/', import.meta.url);
  const read = file => JSON.parse(fs.readFileSync(new URL(file, root), 'utf8'));
  const catalog = new Map(read('index.json').plugins.map(p => [p.id, p]));
  const histories = new Map();
  function versionsOf(plugin) {
    if (!histories.has(plugin.id)) {
      const digest = plugin.history.checksum.slice('sha256:'.length);
      const history = read(`plugins/${plugin.id}/${digest}.json`);
      histories.set(plugin.id, new Set(history.releases.map(r => r.version)));
    }
    return histories.get(plugin.id);
  }

  const existing = await github.paginate(api.listLabelsForRepo, { ...repo, per_page: 100 });
  const existingNames = new Set(existing.map(label => label.name.toLowerCase()));
  for (const [name, [color, description]] of Object.entries(labels)) {
    if (!existingNames.has(name.toLowerCase())) {
      await api.createLabel({ ...repo, name, color, description });
    }
  }

  async function reconcileIssue(issue) {
    if (issue.pull_request) return;
    const desired = listingLabels(issue, catalog, versionsOf);
    const current = issue.labels.map(label => (typeof label === 'string' ? label : label.name));
    const request = { ...repo, issue_number: issue.number };
    const add = desired.filter(name => !current.includes(name));
    if (add.length) await api.addLabels({ ...request, labels: add });
    for (const name of current.filter(name => Object.hasOwn(labels, name) && !desired.includes(name))) {
      try {
        await api.removeLabel({ ...request, name });
      } catch (error) {
        if (error?.status !== 404) throw error;
      }
    }
  }

  if (context.eventName === 'issues' && context.payload?.issue) {
    await reconcileIssue(context.payload.issue);
    return;
  }

  // Rescan closed submissions as well: closing an issue is not proof of listing.
  for await (const page of github.paginate.iterator(api.listForRepo, { ...repo, state: 'all', per_page: 100 })) {
    for (const issue of page.data) {
      await reconcileIssue(issue);
    }
  }
}
