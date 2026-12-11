const MINUTE = 60_000;
const clock = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const weekday = new Intl.DateTimeFormat('en-GB', { weekday: 'short' });

export function usageLevel(percent) {
  return percent >= 90 ? 'red' : percent >= 75 ? 'amber' : 'plain';
}
function localTime(date, now) {
  if (!Number.isFinite(date.getTime())) return '—';
  const time = clock.format(date);
  return date.toDateString() === now.toDateString() ? time : `${weekday.format(date)} ${time}`;
}
export function resetTime(seconds, now = new Date()) {
  return Number.isFinite(seconds) ? localTime(new Date(seconds * 1000), now) : '—';
}
const percentText = value => `${Math.floor(value)}%`;
const bar = value => `<progress class="usage-bar ${usageLevel(value)}" max="100" value="${Math.max(0, Math.min(100, value))}" aria-hidden="true"></progress>`;

// One read at a time. Keep the old answer during a refresh, but never keep it through unpairing.
export function usagePanel(meter, { load, changed, closeIcon, esc }) {
  let enabled = false, answer, pending, readAt, hiddenAt, failure, denied = false;

  function update() {
    const rows = answer?.rows ?? [];
    let fullest = -Infinity;
    for (const row of rows) if (Number.isFinite(row.used_percent)) fullest = Math.max(fullest, row.used_percent);
    const known = Number.isFinite(fullest), allFailed = rows.length > 0 && rows.every(row => row.error);
    const failed = Boolean(failure) && !denied;
    meter.hidden = !known && !allFailed && !failed;
    meter.dataset.level = known ? usageLevel(fullest) : 'plain';
    meter.innerHTML = known ? `${bar(fullest)}<span>${percentText(fullest)}</span>` : allFailed || failed ? '<span>!</span>' : '';
    meter.setAttribute('aria-label', known
      ? `Usage: ${percentText(fullest)} in fullest window`
      : allFailed
        ? 'Usage: no login could be read'
        : failed
          ? 'Usage: could not be read; open to retry'
          : 'Usage');
    changed();
  }
  async function refresh() {
    if (!enabled || pending) return;
    const request = pending = new AbortController();
    update();
    try {
      const result = await load(AbortSignal.any([request.signal, AbortSignal.timeout(20_000)]));
      if (pending !== request) return;
      answer = result; readAt = Date.now(); failure = null; denied = false;
    } catch (error) {
      if (pending !== request) return;
      denied = error?.status === 401 || error?.status === 403;
      if (denied) { answer = null; readAt = null; }
      failure = error?.message || 'Usage could not be read.';
    } finally {
      if (pending === request) { pending = null; update(); }
    }
  }
  function open() { if (readAt == null || failure || Date.now() - readAt > MINUTE) refresh(); }
  function willHide() { hiddenAt ??= Date.now(); }
  function resume() {
    if (document.hidden) return;
    if (hiddenAt != null && Date.now() - hiddenAt >= 5 * MINUTE) refresh();
    hiddenAt = null;
  }
  document.addEventListener('visibilitychange', () => { if (document.hidden) willHide(); else resume(); });
  addEventListener('pagehide', willHide);
  addEventListener('pageshow', resume);

  function markup() {
    const groups = new Map(), now = new Date();
    for (const row of answer?.rows ?? []) {
      const key = JSON.stringify([row.harness, row.login]);
      if (!groups.has(key)) groups.set(key, []);
      groups.get(key).push(row);
    }
    let rows = '';
    for (const windows of groups.values()) {
      const first = windows.at(0);
      rows += `<div class="usage-group"><h3>${esc(first.harness)} <span>${esc(first.login)}</span></h3>${windows.map(r => {
        if (r.error) return `<p class="usage-error">${esc(r.error)}</p>`;
        const used = Number.isFinite(r.used_percent), level = used ? usageLevel(r.used_percent) : 'plain';
        return `<div class="usage-window ${level}"><span>${esc(r.window || '—')}</span><span>${used ? bar(r.used_percent) : ''}</span>
          <span class="usage-percent">${used ? percentText(r.used_percent) : '—'}${r.binding ? ' *' : ''}</span><span class="usage-reset">${resetTime(r.resets_at, now)}</span></div>`;
      }).join('')}</div>`;
    }
    const state = pending ? 'reading…' : failure || (rows ? '' : 'No usage reported.');
    return `<div class="veil" data-do="close"><section class="sheet usage-sheet" role="dialog" aria-modal="true" aria-labelledby="usage-title">
      <header><h2 id="usage-title">Usage</h2><button type="button" class="icon" data-do="close" aria-label="Close">${closeIcon}</button></header>
      ${state ? `<p role="status">${esc(state)}</p>` : ''}${rows}
      <div class="usage-foot"><span>${answer ? `Read at ${localTime(new Date(answer.at), now)}` : 'Not read yet'}</span>
      <button type="button" data-do="refreshusage" aria-disabled="${!!pending}">Refresh</button></div></section></div>`;
  }
  return {
    start() { enabled = true; refresh(); },
    clear() {
      enabled = false; pending?.abort(); pending = null;
      answer = null; readAt = null; hiddenAt = null; failure = null; denied = false;
      update();
    },
    open, refresh, markup,
  };
}
