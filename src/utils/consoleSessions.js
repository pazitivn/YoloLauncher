const MAX_PER_TAB = 10_000;

// The initial snapshot and the live subscription overlap. Sequence numbers
// distinguish a replay from a genuinely repeated line, even in the same ms.
export function mergeLogs(previous, entries) {
  const next = { ...previous };
  const changed = new Set();
  for (const entry of entries) {
    const id = entry.launch_id;
    const existing = next[id];
    if (existing && entry.seq <= existing.lastSeq) continue;
    if (!changed.has(id)) {
      next[id] = existing ? { ...existing, logs: [...existing.logs] } : {
        id,
        instanceId: entry.instance_id,
        instanceName: entry.instance_name ?? entry.instance_id,
        label: new Date(entry.timestamp).toLocaleTimeString([], {
          hour: '2-digit', minute: '2-digit', second: '2-digit',
        }),
        logs: [],
      };
      changed.add(id);
    }
    const tab = next[id];
    tab.logs.push(entry);
    tab.lastSeq = entry.seq;
    tab.running = entry.crashed == null;
    tab.crashed = entry.crashed === true;
  }
  for (const id of changed) {
    const tab = next[id];
    if (tab.logs.length > MAX_PER_TAB) tab.logs = tab.logs.slice(-MAX_PER_TAB);
  }
  return next;
}
