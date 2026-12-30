function() {
  const slot = '__codexProjectSortActive';
  const prev = globalThis[slot];
  if (prev && typeof prev.dispose === 'function') {
    try {
      prev.dispose();
    } catch {}
  }

  const key = 'unified-sidebar-' + 'project-order-v1';
  const prefKey = 'flat-project-sidebar-preferences-v1';
  const sortKey = 'codex-sidebar-sort-mode-v1';
  const signals = new Map();
  for (const obj of this) {
    const k = Object.getOwnPropertyDescriptor(obj, 'key')?.value;
    if (k !== key && k !== prefKey && k !== sortKey) continue;
    const sig = Object.getOwnPropertyDescriptor(obj, 'value$')?.value;
    if (sig?.get && sig?.set && sig?.subscribe) signals.set(k, sig);
  }
  const order = signals.get(key);
  if (!order) return null;

  let base = order.get();
  let applied;
  let ids = [];
  let stopped = false;
  let timer = null;
  let recentWrites = [];
  const prefix = 'codex:project:';
  const WINDOW_MS = 2000;
  const MAX_REACTIVE_WRITES = 6;

  const same = (a, b) =>
    a === b || (Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((k, i) => k === b[i]));
  const manual = () =>
    (signals.get(sortKey)?.get() ?? signals.get(prefKey)?.get()?.projectSortMode) === 'manual';
  let lastManual = manual();

  const notify = () => {
    const fn = globalThis.__codexProjectSortNotify;
    if (typeof fn !== 'function') return;
    try {
      fn('state');
    } catch {}
  };

  const refresh = (fromApply = false) => {
    if (stopped) return;
    const current = order.get();
    const curManual = manual();
    const manualChanged = curManual !== lastManual;
    if (manualChanged) lastManual = curManual;
    const externalOrderChange = applied !== undefined && !same(current, applied);
    if (!same(current, applied)) base = current;
    if (!Array.isArray(base)) {
      if (manualChanged) notify();
      return;
    }
    let next = base;
    if (!curManual && ids.length) {
      const allowed = new Set(ids.map((id) => prefix + id));
      const existing = new Set(base);
      const sorted = Array.from(allowed).filter((k) => existing.has(k));
      let i = 0;
      next = base.map((item) => (allowed.has(item) ? sorted[i++] : item));
    }
    if (!same(current, next)) {
      if (!fromApply) {
        const now = Date.now();
        recentWrites = recentWrites.filter((t) => now - t < WINDOW_MS);
        if (recentWrites.length >= MAX_REACTIVE_WRITES) {
          return;
        }
        recentWrites.push(now);
      }
      applied = next;
      order.set(next);
    }
    if (manualChanged || externalOrderChange) notify();
  };

  const scheduleRefresh = () => {
    if (stopped || timer !== null) return;
    timer = setTimeout(() => {
      timer = null;
      refresh(false);
    }, 0);
  };

  const unsub = Array.from(signals.values(), (s) => s.subscribe(scheduleRefresh));

  function status() {
    const rows = Array.from(document.querySelectorAll('[data-app-action-sidebar-project-id]'));
    const keys = new Set(ids);
    const visible = Array.from(
      new Set(
        rows
          .map((r) => r.getAttribute('data-app-action-sidebar-project-id'))
          .filter(Boolean)
          .map((k) => (k.startsWith(prefix) ? k.slice(prefix.length) : k))
          .filter((k) => keys.has(k)),
      ),
    );
    const actual = (order.get() ?? [])
      .filter((k) => k.startsWith(prefix))
      .map((k) => k.slice(prefix.length))
      .filter((k) => keys.has(k));
    const ordered = (list) => list.every((id, i) => i === 0 || ids.indexOf(list[i - 1]) < ids.indexOf(id));
    return {
      manual: manual(),
      matched: actual.length,
      sorted: ordered(actual),
      rows: visible.length,
      verified: visible.length > 0 && ordered(visible),
    };
  }

  const api = {
    apply(list) {
      if (stopped) return status();
      ids = list;
      recentWrites = [];
      refresh(true);
      return status();
    },
    status,
    dispose() {
      if (stopped) return true;
      stopped = true;
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
      for (const stop of unsub) {
        try {
          stop();
        } catch {}
      }
      if (globalThis[slot] === api) {
        delete globalThis[slot];
      }
      if (applied !== undefined && same(order.get(), applied)) order.set(base);
      return same(order.get(), base);
    },
  };

  globalThis[slot] = api;
  return api;
}
