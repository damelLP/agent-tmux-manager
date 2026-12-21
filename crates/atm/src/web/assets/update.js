// The owner's OK for an update. Everything shown about a commit is what atmd read itself; the tap sends back
// exactly the commit that was shown, and atmd installs it only if it is still the head of main.
const clock = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const EVERY = 3_000;
const RECOVER_WITHIN = 100_000;
const DISMISSED = 'atm.dismissed-update';
// For an older outcome, use its content: reporting or restoring the file can change its mtime.
const resultKey = last => last ? JSON.stringify([last.run_id ?? last.commit, last.line]) : null;
const deadline = () => Date.now() + RECOVER_WITHIN;
const track = (commit, last) => ({ commit, before: resultKey(last), until: deadline(), confirmed: false });

export const short = commit => String(commit ?? '').slice(0, 12);

export function distance(head, live) {
  if (head.commit === live) return 'same as live';
  if (!Number.isFinite(head.ahead)) return 'cannot be compared with what is live';
  return head.ahead === 1 ? '1 commit after live' : `${head.ahead} commits after live`;
}

// `sent.before` identifies the result read before the tap, not the time its file was last written.
// atmd says when an updater it started never came: that is an outcome too.
export function progress(sent, status) {
  const { running, last } = status;
  if (running?.commit === sent.commit) return { state: 'running', text: `Installing ${short(sent.commit)}: ${running.step}` };
  if (!running && last?.commit === sent.commit && resultKey(last) !== sent.before) return { state: 'ended', text: last.line, reason: last.reason };
  if (!sent.confirmed) return { state: 'started', text: 'Checking whether the update started…', reason: sent.error };
  return { state: 'started', text: `Update to ${short(sent.commit)} started` };
}

// One request at a time. `look` fetches main and is asked for only by the owner's hand; `status` is cheap and
// is asked for again and again while following an update, even after the sheet closes.
export function updatePanel(mark, { look, status, install, banner, bannerText, bannerStatus, changed, closeIcon, esc }) {
  let enabled = false, state = null, head = null, lookedAt = null, pending = null, doing = null;
  let failure = null, denied = false, asked = null, sent = null, refusal = null, timer = null;
  let dismissed = null, shownResult = null;
  try { dismissed = localStorage.getItem(DISMISSED); } catch { /* Storage may be unavailable. */ }
  function remember(key) {
    if (key === dismissed) return;
    dismissed = key;
    try {
      if (key === null) localStorage.removeItem(DISMISSED);
      else localStorage.setItem(DISMISSED, key);
    } catch { /* Keep working for this page. */ }
  }

  function setExpanded(expanded) {
    bannerText.setAttribute('aria-expanded', String(expanded));
    if (!expanded) bannerText.scrollTop = 0;
  }
  function toggleResult() {
    if (!banner.hidden) setExpanded(bannerText.getAttribute('aria-expanded') !== 'true');
  }
  bannerText.addEventListener('click', () => {
    if (!String(getSelection())) toggleResult();
  });
  bannerText.addEventListener('keydown', e => {
    if (e.isComposing || e.ctrlKey || e.metaKey || e.altKey || (e.key !== 'Enter' && e.key !== ' ')) return;
    e.preventDefault();
    e.stopPropagation(); // Enter elsewhere in the app focuses the message box.
    if (!e.repeat) toggleResult();
  });

  const stage = () => sent && state ? progress(sent, state) : null;
  const atWork = now => Boolean(state?.running) || now?.state === 'started' || now?.state === 'running';

  function update() {
    mark.hidden = !enabled || denied || (!state && !failure);
    mark.textContent = state ? state.version : failure && !denied ? '!' : '';
    mark.setAttribute('aria-label', state ? `atm ${state.version}: update` : 'Update atm: could not be read; open to retry');
    const result = enabled && !denied && !atWork(stage()) ? state?.last?.line ?? '' : '';
    const key = result ? resultKey(state.last) : null;
    const visible = key === dismissed ? null : key;
    if (visible !== shownResult) {
      shownResult = visible;
      setExpanded(false);
      bannerStatus.textContent = visible === null ? '' : result;
    }
    banner.hidden = visible === null;
    if (bannerText.textContent !== result) bannerText.textContent = result;
    changed();
  }
  function take({ head: seen, ...rest }) {
    state = rest;
    if (seen !== undefined) { head = seen; lookedAt = Date.now(); }
    if (state.running) {
      // An update somebody else started, or one from before this page was loaded.
      if (state.running.commit !== sent?.commit) sent = track(state.running.commit, state.last);
      // atmd writes queued before systemd answers and can restore the old outcome on refusal.
      if (state.running.step !== 'queued') { sent.confirmed = true; sent.until = deadline(); }
    } else if (sent && state.last && resultKey(state.last) !== sent.before) {
      // The last result is what the owner needs now, even if a faster or later update's running phase was missed.
      sent = null;
    } else if (sent && Date.now() >= sent.until) {
      refusal = sent.confirmed
        ? 'Could not confirm how the update ended. Check the last result before trying again.'
        : sent.error || 'Could not confirm that the update started. Check the last result before trying again.';
      sent = null; head = null;
    }
  }
  function follow() {
    clearTimeout(timer); timer = null;
    // A page reloaded during the restart need not have a working status or a tracked install yet.
    if (!enabled || denied || !(atWork(stage()) || (!state && failure))) return;
    timer = setTimeout(() => { timer = null; read(status, 'status'); }, EVERY);
  }
  async function read(load, what) {
    if (!enabled || pending) return;
    const request = pending = new AbortController();
    doing = what; update();
    let again = false, posted = false;
    try {
      const signal = AbortSignal.any([request.signal, AbortSignal.timeout(100_000)]);
      const answer = what === 'install'
        ? await load(signal, tracking => { sent = tracking; posted = true; })
        : await load(signal);
      if (pending !== request) return;
      if (what === 'install') {
        sent.confirmed = true; sent.until = deadline();
        remember(null);
      } else take(answer);
      failure = null; denied = false;
    } catch (error) {
      if (pending !== request) return;
      if (what === 'install') {
        const uncertain = !error?.refused && (
          error?.unreadable || error instanceof TypeError || error?.name === 'TimeoutError' || [502, 503, 504].includes(error?.status)
        );
        if (posted && uncertain) {
          // A missing reply or a transport error does not prove the install was refused. Read status only;
          // never repeat the POST, and give up only after a reachable status shows no new update.
          sent.until = deadline();
          if (error?.status >= 500 && !error.unreadable) sent.error = error.message;
        } else {
          if (posted) sent = null;
          refusal = error?.message || 'atm did not answer.'; again = true;
        }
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
    read(async (signal, post) => {
      const before = await status(signal);
      signal.throwIfAborted();
      take(before);
      post(track(commit, before.last));
      await install(commit, signal);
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
    dismiss() {
      if (banner.hidden || !state?.last) return;
      remember(resultKey(state.last));
      update();
    },
    look() {
      if (pending) return;
      asked = null; refusal = null;
      read(look, 'look');
    },
    open, ask, cancel, confirm, markup,
  };
}
