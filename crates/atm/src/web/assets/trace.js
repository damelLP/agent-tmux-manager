// One visible trace, scoped to the daemon's run name. Step bodies never arrive in the feed.
export function tracePanel(scroller, mark, { follow, readEvents, get, esc, clock }) {
  let shown, pending;
  const first = t => {
    let n = Infinity;
    for (const turn of t.turns.keys()) n = Math.min(n, turn);
    return n;
  };
  const url = t => `/api/trace/${encodeURIComponent(t.id)}`;
  const forRun = t => `run=${encodeURIComponent(t.run)}`;
  const nearby = () => [...scroller.querySelectorAll('[data-trace-row]')];
  const edge = () => scroller.getBoundingClientRect().top;

  function watch(id, present) {
    if (shown && shown.id === id && !(present && !shown.present)) {
      shown.present = present;
      return;
    }
    if (!shown && !id) return;
    shown?.unfollow();
    shown?.abort.abort();
    shown = null;
    scroller.replaceChildren();
    mark.textContent = '';
    mark.className = '';
    if (!id) return;
    const t = shown = { id, present, run: null, mark: 'loading', turns: new Map(), open: new Set(), bodies: new Map(), abort: new AbortController() };
    t.unfollow = follow(url(t), (type, line) => {
      if (type === 'error') throw Object.assign(Error(line.error), { status: line.status });
      if (type !== 'trace') return;
      if (line.run != null) {
        if (t.run !== line.run) {
          t.run = line.run;
          t.turns.clear(); t.open.clear(); t.bodies.clear();
          t.reading = false; t.noEarlier = false; t.earlierError = ''; t.jump = 'tail';
        }
        t.mark = 'loading'; t.error = '';
      } else if (line.live) t.mark = 'live';
      else if (line.end) { t.mark = 'ended'; queue(); return false; }
      else add(t, line);
      queue();
    }, failure => {
      if (failure?.status && failure.status < 500) {
        // Do not leave prior output on screen after a new refusal.
        t.turns.clear(); t.open.clear(); t.bodies.clear(); t.run = null;
        t.mark = failure.status === 404 ? 'ended' : '';
        t.error = failure.message;
        queue();
        return false;
      }
      t.mark = 'offline'; t.error = failure?.message || 'Trace disconnected; trying again.';
      queue();
    });
    paint();
  }

  function add(t, line) {
    const { turn, ended, cut, step } = line, n = (turn || ended || cut || step)?.turn;
    if (!n) return;
    if (!t.turns.has(n)) t.turns.set(n, { steps: new Map() });
    const item = t.turns.get(n);
    if (turn) item.start = turn;
    if (ended) item.end = ended;
    if (cut) item.cut = cut;
    if (step) item.steps.set(step.n, step);
  }
  function size(bytes) {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1048576) return `${(bytes / 1024).toFixed(1)} KiB`;
    return `${(bytes / 1048576).toFixed(1)} MiB`;
  }
  function renderTurn(t, n, turn) {
    const start = turn.start, end = turn.end;
    const by = start?.schedule ? `schedule ${start.schedule}` : [start?.from, start?.message].filter(Boolean).join(' ');
    let html = `<div class="trace-turn" data-trace-row="turn-${n}">turn ${n}${by ? ` · ${esc(by)}` : ''}${start ? ` · ${clock(start.at)}` : ''}</div>`;
    if (turn.cut) html += `<div class="trace-line trace-cut" data-trace-row="cut-${n}">… ${turn.cut.left_out} earlier lines left out by the daemon</div>`;
    let previous;
    for (const [key, step] of [...turn.steps].sort(([a], [b]) => a - b)) {
      const id = `step-${key}`;
      if (step.kind === 'tool_call') {
        html += `<div class="trace-line trace-call" data-trace-row="${id}">▸ <b>${esc(step.tool)}</b> ${esc(step.label)}</div>`;
      } else if (step.kind === 'tool_result') {
        const open = t.open.has(key), body = t.bodies.get(key), call = step.call !== previous && turn.steps.get(step.call);
        html += `<div data-trace-row="${id}"><button type="button" class="trace-line trace-result ${step.ok ? 'ok' : 'bad'}" data-trace-step="${key}" aria-expanded="${open}">${step.ok ? '✓' : '✗'} ${size(step.size)} ${open ? '▾' : '▸'} result${call ? ` · ${esc(call.tool)} ${esc(call.label)}` : ''}</button>`;
        if (open) html += `<pre class="trace-line trace-body">${esc(body?.error || body?.body || (body ? '(empty result)' : 'Reading…'))}${body?.truncated ? '\n… truncated by the daemon' : ''}</pre>`;
        html += '</div>';
      } else {
        html += `<div class="trace-line${step.kind === 'thinking' ? ' trace-dim' : ''}" data-trace-row="${id}">${esc(step.text)}</div>`;
      }
      previous = key;
    }
    if (end) {
      const how = end.how, ok = how.kind === 'answered';
      const label = ok ? 'turn ended' : how.kind === 'interrupted' ? `interrupted by ${how.by}` :
        how.kind === 'error' ? `ended in an error: ${how.why}` : 'the agent stopped';
      html += `<div class="trace-line trace-end${ok ? '' : ' bad'}" data-trace-row="end-${n}">■ ${esc(label)} · ${clock(end.at)}</div>`;
    }
    return html;
  }

  function queue() {
    if (pending != null) return;
    pending = requestAnimationFrame(() => { pending = null; paint(); });
  }
  function paint() {
    const t = shown;
    if (!t) return;
    if (mark.textContent !== t.mark) mark.textContent = t.mark;
    mark.classList.toggle('live', t.mark === 'live');
    const tail = !t.keepPlace && scroller.scrollHeight - scroller.clientHeight - scroller.scrollTop < 8, top = edge();
    t.keepPlace = false;
    const anchor = nearby().find(el => el.getBoundingClientRect().bottom > top);
    const offset = anchor?.getBoundingClientRect().top - top;
    const focus = document.activeElement?.dataset;
    const step = focus?.traceStep, earlier = focus?.traceEarlier != null;
    const more = t.run && first(t) > 1 && t.turns.size && !t.noEarlier && t.mark !== 'ended';
    scroller.innerHTML = (more ? `<button type="button" class="trace-earlier" data-trace-earlier${t.mark !== 'live' ? ' disabled' : ''}>${t.reading ? 'Reading earlier turns…' : '↑ Earlier turns'}</button>` : '') +
      (t.error || t.earlierError ? `<p class="trace-line trace-dim">${esc(t.error || t.earlierError)}</p>` : '') +
      ([...t.turns].sort(([a], [b]) => a - b).map(([n, turn]) => renderTurn(t, n, turn)).join('') ||
        (t.error ? '' : `<p class="empty">${t.mark === 'loading' ? 'Reading trace…' : 'No turns yet.'}</p>`));
    if (t.jump === 'earlier') scroller.scrollTop = 0;
    else if (t.jump === 'tail' || tail) scroller.scrollTop = scroller.scrollHeight;
    else if (anchor) {
      const next = nearby().find(el => el.dataset.traceRow === anchor.dataset.traceRow);
      if (next) scroller.scrollTop += next.getBoundingClientRect().top - edge() - offset;
    }
    t.jump = null;
    if (step != null) [...scroller.querySelectorAll('[data-trace-step]')].find(el => el.dataset.traceStep === step)?.focus({ preventScroll: true });
    if (earlier) scroller.querySelector('[data-trace-earlier]')?.focus({ preventScroll: true });
  }

  const shortRead = t => AbortSignal.any([t.abort.signal, AbortSignal.timeout(10000)]);
  async function earlier(t) {
    if (t.reading || t.mark !== 'live') return;
    const run = t.run, lines = [], signal = shortRead(t);
    t.reading = true; t.earlierError = ''; paint();
    try {
      const end = await readEvents(`${url(t)}?before=${first(t)}&${forRun(t)}`, signal, (type, line) => {
        if (type === 'error') throw Error(line.error);
        if (type !== 'trace') return;
        if (line.end) return false;
        if (!line.run) lines.push(line);
      });
      if (end !== false) throw Error('Earlier turns did not finish loading.');
      if (shown !== t || t.run !== run) return;
      for (const line of lines) add(t, line);
      t.noEarlier = !lines.length;
      if (lines.length) t.jump = 'earlier';
    } catch (error) {
      if (shown === t && t.run === run) t.earlierError = error.message;
    } finally {
      if (shown === t && t.run === run) { t.reading = false; queue(); }
    }
  }
  async function toolBody(t, step) {
    const run = t.run;
    // Opening a long result should show its beginning, rather than following its last row.
    t.keepPlace = true;
    if (t.open.delete(step)) { paint(); return; }
    t.open.add(step); paint();
    if (t.bodies.has(step)) return;
    t.bodies.set(step, null); // Only one in-flight read per step, even if closed and reopened.
    let value;
    try { value = await (await get(`${url(t)}/step/${step}?${forRun(t)}`, shortRead(t))).json(); }
    catch (error) { value = { error: error.message }; }
    if (shown !== t || t.run !== run) return;
    // A failed read can be retried next time the caller opens it.
    t.bodies.set(step, value); t.keepPlace = true; queue();
  }
  scroller.addEventListener('click', e => {
    if (!shown?.run) return;
    if (e.target.closest('[data-trace-earlier]')) return earlier(shown);
    const step = e.target.closest('[data-trace-step]')?.dataset.traceStep;
    if (step != null) {
      const key = Number(step);
      if (shown.bodies.get(key)?.error) shown.bodies.delete(key);
      toolBody(shown, key);
    }
  });
  return { watch };
}
