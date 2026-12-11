// The owner's OK for an update. Everything shown about a commit is what atmd read itself; the tap sends back
// exactly the commit that was shown, and atmd installs it only if it is still the head of main.
const clock = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const EVERY = 3_000, UNSEEN = 30_000;

export const short = commit => String(commit ?? '').slice(0, 12);

export function distance(head, live) {
  if (head.commit === live) return 'same as live';
  if (!Number.isFinite(head.ahead)) return 'cannot be compared with what is live';
  return head.ahead === 1 ? '1 commit after live' : `${head.ahead} commits after live`;
}

// Where the update that was started stands. `sent.before`: when the last outcome was written, as read just
// before the tap. The outcome of this update is one written after that.
export function progress(sent, status, now) {
  const { running, last } = status;
  if (running?.commit === sent.commit) return { state: 'running', text: `Installing ${short(sent.commit)}: ${running.step}` };
  if (!running && last?.commit === sent.commit && last.at !== sent.before) return { state: 'ended', text: last.line, reason: last.reason };
  if (now - sent.at >= UNSEEN) {
    return { state: 'unseen', text: `No updater has been seen at work on ${short(sent.commit)}. Its unit says why: journalctl --user -u atm-update` };
  }
  return { state: 'started', text: `Update to ${short(sent.commit)} started` };
}

// One request at a time. `look` fetches main and is asked for only by the owner's hand; `status` is cheap and
// is asked for again and again while an update is at work and the sheet is open.
export function updatePanel(mark, { look, status, install, changed, shown, closeIcon, esc }) {
  let enabled = false, state = null, head = null, lookedAt = null, pending = null, doing = null;
  let failure = null, denied = false, asked = null, sent = null, refusal = null, timer = null;

  const stage = () => sent && state ? progress(sent, state, Date.now()) : null;
  const atWork = now => Boolean(state?.running) || now?.state === 'started' || now?.state === 'running';

  function update() {
    mark.hidden = !enabled || denied || (!state && !failure);
    mark.textContent = state ? state.version : failure && !denied ? '!' : '';
    mark.setAttribute('aria-label', state ? `atm ${state.version}: update` : 'Update atm: could not be read; open to retry');
    changed();
  }
  function take({ head: seen, ...rest }) {
    state = rest;
    if (seen !== undefined) { head = seen; lookedAt = Date.now(); }
    // An update somebody else started, or one from before this page was loaded.
    if (state.running && state.running.commit !== sent?.commit) sent = { commit: state.running.commit, at: Date.now(), before: null };
  }
  function follow() {
    clearTimeout(timer); timer = null;
    if (!enabled || !shown() || !sent || stage()?.state === 'ended') return;
    timer = setTimeout(() => { timer = null; if (shown()) read(status, 'status'); }, EVERY);
  }
  async function read(load, what) {
    if (!enabled || pending) return;
    const request = pending = new AbortController();
    doing = what; update();
    let again = false;
    try {
      const answer = await load(AbortSignal.any([request.signal, AbortSignal.timeout(70_000)]));
      if (pending !== request) return;
      if (what === 'install') sent = answer; else take(answer);
      failure = null; denied = false;
    } catch (error) {
      if (pending !== request) return;
      if (what === 'install') {
        // The daemon's own words: main has moved, the commit is already live, or the updater could not start.
        refusal = error?.message || 'atm did not answer.'; again = true;
      } else {
        denied = error?.status === 401 || error?.status === 403;
        if (denied) { state = null; head = null; sent = null; }
        failure = error?.message || 'atm did not answer.';
      }
    } finally {
      if (pending === request) {
        pending = null; doing = null; update();
        if (again) read(look, 'look'); else follow();
      }
    }
  }
  function open() { asked = null; read(look, 'look'); }
  function ask() {
    if (!head || pending || atWork(stage()) || head.commit === state?.commit) return;
    asked = head.commit; changed();
  }
  function cancel() { asked = null; changed(); }
  function confirm() {
    const commit = asked;
    if (!commit || pending) return;
    asked = null; refusal = null;
    read(async signal => {
      // What the last update left, read now: an outcome written after it is this update's.
      const before = await status(signal);
      signal.throwIfAborted();
      take(before);
      await install(commit);
      return { commit, at: Date.now(), before: before.last?.at ?? null };
    }, 'install');
  }

  function markup() {
    const now = stage(), following = sent && now?.state !== 'ended';
    const said = [];
    if (refusal) said.push(`<p class="update-refused" role="alert">${esc(refusal)}</p>`);
    const reading = doing === 'look' ? 'Looking at main…' : doing === 'install' ? 'Starting the update…' : '';
    const failed = !failure ? '' : following ? 'atm is not answering (it restarts during an update). Asking again…' : failure;
    if (reading || failed) said.push(`<p role="status">${esc(reading || failed)}</p>`);
    if (now) said.push(`<p class="update-now" role="status">${esc(now.text)}${now.reason ? `<br>${esc(now.reason)}` : ''}</p>`);

    let facts = '';
    if (state) facts += `<dt>Live</dt><dd>atm ${esc(state.version)} (${state.commit ? esc(short(state.commit)) : 'commit not known'})</dd>`;
    if (head && state) {
      facts += `<dt>Main</dt><dd><code>${esc(head.commit)}</code><span class="update-subject">${esc(head.subject)}</span>${esc(distance(head, state.commit))}</dd>`;
    }
    if (state?.last) {
      const { line, reason, log } = state.last;
      // The log is for an update that did not go live.
      facts += `<dt>Last</dt><dd>${esc(line)}${reason ? `<br>${esc(reason)}<br><code>${esc(log)}</code>` : ''}</dd>`;
    }
    const can = head && state && !atWork(now) && head.commit !== state.commit;
    const buttons = !can ? '' : asked === head.commit
      ? `<p>Install exactly this commit, and restart atm?</p><div class="btns"><button type="button" data-do="updatecancel">Cancel</button>
        <button type="button" class="danger" data-do="updateinstall" aria-disabled="${!!pending}">Yes, install ${esc(short(head.commit))}</button></div>`
      : `<div class="btns"><button type="button" data-do="updateask" aria-disabled="${!!pending}">Install ${esc(short(head.commit))}</button></div>`;
    // usage-sheet: the look, the focus and the Tab handling of the usage sheet.
    return `<div class="veil" data-do="close"><section class="sheet usage-sheet update-sheet" role="dialog" aria-modal="true" aria-labelledby="update-title">
      <header><h2 id="update-title">Update atm</h2><button type="button" class="icon" data-do="close" aria-label="Close">${closeIcon}</button></header>
      ${said.join('')}${facts ? `<dl class="update-facts">${facts}</dl>` : ''}${buttons}
      <div class="usage-foot"><span>${lookedAt ? `Main looked at ${clock.format(new Date(lookedAt))}` : 'Main not looked at yet'}</span>
      <button type="button" data-do="updatelook" aria-disabled="${!!pending}">Look again</button></div></section></div>`;
  }
  return {
    start() { enabled = true; read(status, 'status'); },
    clear() {
      enabled = false; pending?.abort(); pending = null; doing = null; clearTimeout(timer); timer = null;
      state = null; head = null; lookedAt = null; failure = null; denied = false; asked = null; sent = null; refusal = null;
      update();
    },
    look() {
      if (pending) return;
      asked = null; refusal = null;
      if (stage()?.state === 'ended') sent = null;
      read(look, 'look');
    },
    open, ask, cancel, confirm, markup,
  };
}
