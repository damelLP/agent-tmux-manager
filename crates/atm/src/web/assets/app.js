import { pictureViewer } from './viewer.js';
import { tracePanel } from './trace.js';
import { usagePanel } from './usage.js';
import { updatePanel } from './update.js';
import { pushPanel } from './push.js';
import { keepMath, typesetMath } from './math.js';

const $ = (selector, at = document) => at.querySelector(selector);
const app = $('#app'), stage = $('#stage'), box = $('#box'), msgs = $('#msgs'), rows = $('#agent-rows');
const onePane = matchMedia('(width < 700px)'), threePanes = matchMedia('(width >= 1100px)'), touch = matchMedia('(pointer: coarse)');
const gallery = $('#gallery'), artifacts = $('#artifacts');
const esc = value => String(value ?? '').replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const clock = ms => new Date(ms).toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
const day = ms => new Date(ms).toLocaleDateString('en-GB', { weekday: 'short', day: 'numeric', month: 'short' });
const iconPaths = {
  back: '<path d="M15 5l-7 7 7 7"/>', fwd: '<path d="M9 5l7 7-7 7"/>', plus: '<path d="M12 5v14M5 12h14"/>', x: '<path d="M6 6l12 12M18 6L6 18"/>',
  send: '<path d="M12 19.5V5M5.5 11.5L12 5l6.5 6.5"/>',
  bell: '<path d="M18 8a6 6 0 0 0-12 0c0 7-3 7-3 9h18c0-2-3-2-3-9M10 21h4"/>',
  more: '<g fill="currentColor" stroke="none"><circle cx="5" cy="12" r="1.7"/><circle cx="12" cy="12" r="1.7"/><circle cx="19" cy="12" r="1.7"/></g>',
};
const icon = (name, weight = 2.2, size = 22) => `<svg viewBox="0 0 24 24" width="${size}" height="${size}" fill="none" stroke="currentColor" stroke-width="${weight}" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${iconPaths[name]}</svg>`;
$('[data-do="picture"]').innerHTML = icon('plus');
$('[data-do="send"]').innerHTML = icon('send', 3);
$('.details .back').innerHTML = icon('back');

const S = { me: '', agents: [], groups: [], known: new Map(), agent: null, screen: 'agents', focus: onePane.matches ? 'agents' : 'talk', picked: null,
  details: true, room: false, detailView: 'trace', artifact: null, newMark: null,
  conversations: new Map(), menu: false, sheet: null, viewer: null, link: 'on', connected: false, wasConnected: false, lastLive: null, paired: false };
const PAGE = 50;
const FIRST_STATUS_GRACE = 2000;
const convo = (id = S.agent) => {
  if (!id) return null;
  if (!S.conversations.has(id)) S.conversations.set(id, { messages: new Map(), page: PAGE, count: 0, text: '', pictures: [], reply: null,
    endSince: null, seen: null, sending: false });
  return S.conversations.get(id);
};
const compareIds = (a, b) => a.length - b.length || a.localeCompare(b);
const messages = () => {
  const items = [...(convo()?.messages.values() ?? [])];
  const replaced = new Set(items.map(m => m.edits));
  return items.filter(m => !m.withdrawn && !replaced.has(m.id)).sort((a, b) => compareIds(a.id, b.id));
};
const agent = (id = S.agent) => S.known.get(id);
const inConversation = () => !!S.agent && (!onePane.matches || S.screen !== 'agents');
const inTalk = () => inConversation() && (threePanes.matches || S.screen !== 'details');
const liveAgent = () => S.agents.some(a => a.id === S.agent);
const atEnd = () => msgs.scrollHeight - msgs.clientHeight - msgs.scrollTop < 8;
const atTail = () => { msgs.scrollTop = msgs.scrollHeight; };
const byMsg = id => [...msgs.querySelectorAll('.msg')].find(el => el.dataset.msg === id);
const toast = text => {
  const t = $('#toast'); t.textContent = text; t.classList.add('on');
  clearTimeout(toast.timer); toast.timer = setTimeout(() => t.classList.remove('on'), 2600);
};

async function get(path, signal) {
  const response = await fetch(path, { signal, cache: 'no-store' });
  if (response.status === 401 && !signal.aborted) unpaired();
  if (!response.ok) {
    const { error } = await response.json().catch(() => ({}));
    throw Object.assign(Error(error || 'Cannot read from atmd'), { status: response.status });
  }
  return response;
}
async function readEvents(path, signal, receive, activity = () => {}) {
  const response = await get(path, signal);
  const reader = response.body.getReader(), decoder = new TextDecoder();
  let partial = '';
  while (!signal.aborted) {
    const next = await reader.read();
    if (next.done) break;
    activity();
    partial += decoder.decode(next.value, { stream: true });
    let end;
    while (!signal.aborted && (end = partial.indexOf('\n\n')) !== -1) {
      const [type, data] = partial.slice(0, end).split('\n');
      partial = partial.slice(end + 2);
      if (type.startsWith('event: ') && data?.startsWith('data: ')) {
        if (receive(type.slice(7), JSON.parse(data.slice(6))) === false) return false;
      }
    }
  }
}

// Each attempt keeps its own deadline: even a comment heartbeat is activity, and a phone need not
// tell fetch that its old connection is gone. Stopping a feed never stops its replacement.
function follow(path, receive, lost) {
  let done = false, attempt;
  (async () => {
    while (!done) {
      attempt = new AbortController();
      const signal = attempt.signal;
      let timer;
      const activity = () => { clearTimeout(timer); timer = setTimeout(() => attempt.abort(), 40000); };
      activity();
      let failure;
      try { if (await readEvents(path, signal, receive, activity) === false) return; }
      catch (error) { failure = error; }
      finally { clearTimeout(timer); attempt.abort(); }
      if (!done) {
        if (lost(failure) === false) return;
        await new Promise(resolve => setTimeout(resolve, 1000));
      }
    }
  })();
  return () => { done = true; attempt?.abort(); };
}

let unfollowStatus, unfollowHistory, watchId, firstStatusTimer;
function startStatus() {
  unfollowStatus?.();
  clearTimeout(firstStatusTimer);
  // A slow first connection is worth showing; a quick one should not flash the offline bar.
  // The action gate still stays closed until the daemon sends its first status.
  firstStatusTimer = setTimeout(() => {
    if (!S.paired || S.wasConnected) return;
    S.link = 'lost'; drawStatus();
  }, FIRST_STATUS_GRACE);
  unfollowStatus = follow('/api/status', (type, snapshot) => {
    if (type === 'connection') { if (!snapshot.connected) connected(false); return; }
    if (type !== 'status') return;
    const previous = agent()?.untaken.join(), unreadBefore = agent()?.unseen || 0;
    S.me = snapshot.me; S.agents = snapshot.agents; S.groups = snapshot.groups;
    S.pictureLimits = { count: snapshot.picture_count_limit, each: snapshot.picture_limit, total: snapshot.picture_total_limit };
    for (const a of S.agents) S.known.set(a.id, a);
    $('#counts').textContent = `${snapshot.working} working${snapshot.blocked ? ` · ${snapshot.blocked} needs you` : ''}`;
    connected(true);
    if (openOnLoad) {
      const target = openOnLoad; openOnLoad = null; return openLinkedConversation(target);
    }
    if (!S.agent && S.agents.length) {
      S.agent = S.agents[0].id;
      setBox(); drawFocus(); updatePictures();
      startNewMark();
    }
    const unread = agent()?.unseen || 0;
    if (unread > unreadBefore && !watchingEnd()) startNewMark();
    if (!unread && S.newMark?.live) {
      if (S.newMark.snapshot) S.newMark.live = false; else S.newMark = null;
    }
    drawAgents(); drawTalkHead(); drawStatus();
    if (previous !== agent()?.untaken.join() || unreadBefore !== unread) queueMessages();
    watchConversation(); watchDetails();
  }, () => connected(false));
}
function watchConversation(force = false) {
  // Pictures and Artifacts use the same loaded history, even while Talk is off screen.
  const id = inConversation() && S.paired ? S.agent : null;
  if (watchId === id && !force) return;
  watchId = id;
  unfollowHistory?.();
  unfollowHistory = null;
  if (!id) return;
  const c = convo(id); c.count = 0;
  unfollowHistory = follow(`/api/history/${encodeURIComponent(id)}?last=${c.page}`, (type, message) => {
    if (type !== 'message') return;
    c.count++;
    c.messages.set(message.id, message);
    queueMessages();
  }, () => {});
}
function connected(now) {
  if (now === S.connected) return;
  if (now) clearTimeout(firstStatusTimer);
  clearTimeout(connected.timer);
  S.connected = now;
  S.link = now ? (S.wasConnected ? 'back' : 'on') : 'lost';
  if (!now) S.lastLive = Date.now();
  if (now) S.wasConnected = true;
  if (S.link === 'back') connected.timer = setTimeout(() => { S.link = 'on'; drawStatus(); }, 2500);
  drawStatus();
  checkEnd();
}

// Only leaving the agents list pushes an agent step; moving among agents replaces it. Pictures
// add a single extra step. A stale entry from another visit always resolves to the list.
const visit = crypto.randomUUID?.() ?? String(Date.now());
const entry = () => history.state?.visit === visit ? history.state : { d: 0 };
const where = (d, id = null, screen = 'talk', pic = null) => ({ visit, d, id, screen, pic });
const agentHash = (id, screen) => '#/' + encodeURIComponent(id) + (screen === 'details' ? '/details' : '');
const paneOrder = ['agents', 'talk', 'details'];
// Match the agent ids accepted by the notification worker.
const linkId = id => typeof id === 'string' && /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(id);
let openOnLoad = (() => {
  if (!location.hash.startsWith('#/')) return null;
  try {
    const [encoded, sub, extra] = location.hash.slice(2).split('/');
    if (extra !== undefined || (sub !== undefined && sub !== 'details')) return null;
    const id = decodeURIComponent(encoded);
    return linkId(id) ? { id, screen: sub === 'details' ? 'details' : 'talk' } : null;
  } catch (_) { return null; }
})();
history.replaceState(where(0), '', '#/');
function openLinkedConversation({ id, screen }) {
  // The normal status renderer treats a known agent absent from live status as stopped.
  // A later status row replaces this entry, and the normal history feed supplies messages.
  if (!S.known.has(id)) S.known.set(id, { id, untaken: [] });
  go(id, screen);
}
function go(id, screen = 'talk') {
  const loc = agentHash(id, screen), next = where(1, id, screen);
  if (entry().d) history.replaceState(next, '', loc); else history.pushState(next, '', loc);
  route();
}
function route() {
  const st = entry(), wasOpen = inConversation();
  const open = st.d > 0 && S.known.has(st.id), before = S.screen;
  const screen = open ? st.screen : 'agents', change = screen !== before;
  const different = open && S.agent !== st.id;
  const place = different || (open && before === 'agents' && onePane.matches) ? { end: true } : lastScroll;
  if (change) {
    clearTimeout(route.timer);
    app.dataset.move = paneOrder.indexOf(screen) > paneOrder.indexOf(before) ? 'fwd' : 'back';
    route.timer = setTimeout(() => { delete app.dataset.move; }, 240);
  }
  if (!open && st.d === 0 && location.hash !== '#/') history.replaceState(where(0), '', '#/');
  if (different || change) resetSight();
  if (different) { S.agent = st.id; S.picked = null; S.artifact = null; S.newMark = null; }
  S.screen = screen;
  if (different || !wasOpen) startNewMark();
  if (change && (onePane.matches || screen === 'details' || before === 'details')) {
    S.focus = screen === 'agents' && !onePane.matches ? 'talk' : screen;
    if (screen === 'details' && threePanes.matches) S.details = true;
  }
  if (!inTalk()) box.blur();
  S.viewer = open && st.d === 2 ? st.pic : null;
  if (change || different) { S.menu = false; S.sheet = null; }
  drawFocus(); drawAgents(); drawTalkHead(); drawStatus(); drawSheet();
  if (different) setBox(); else grow();
  drawMessages(place); updatePictures();
  checkEnd(); watchConversation();
}
addEventListener('popstate', route);
globalThis.navigator?.serviceWorker?.addEventListener('message', event => {
  const notice = event.data;
  if (event.source?.scriptURL !== new URL('/sw.js', location.origin).href || notice?.type !== 'push-open') return;
  openOnLoad = null;
  if (!linkId(notice.agent)) {
    const { d } = entry();
    if (d) history.go(-d);
    return;
  }
  const target = { id: notice.agent, screen: 'talk' };
  if (S.paired && S.wasConnected) openLinkedConversation(target);
  else openOnLoad = target;
});
function pickAgent(id) {
  const autoFocus = !touch.matches;
  if (!autoFocus) box.blur();
  S.focus = 'talk'; go(id);
  if (autoFocus) box.focus({ preventScroll: true });
}
function drawFocus() {
  app.dataset.screen = S.screen;
  app.classList.toggle('has-details', !!S.agent && S.details);
  app.classList.toggle('more-room', S.room);
  for (const pane of paneOrder) $(`.${pane}`).classList.toggle('focused', S.focus === pane);
  watchDetails();
}
function setDetails(show, focus = show ? 'details' : 'talk') {
  const place = scrollPlace() ?? lastScroll;
  S.details = show; S.focus = focus; S.menu = false;
  drawFocus(); drawTalkHead();
  grow(); restoreScroll(place); rememberScroll();
}

const workAge = since => {
  const sec = Math.max(0, Math.floor((Date.now() - since) / 1000));
  return sec < 60 ? `${sec}s` : sec < 3600 ? `${Math.floor(sec / 60)}m` : `${Math.floor(sec / 3600)}h`;
};
function drawAgents() {
  const top = rows.scrollTop;
  rows.innerHTML = S.groups.map(g => `${g.title ? `<div class="group${g.needs ? ' needs' : ''}"><span>${esc(g.title)}</span></div>` : ''}${g.ids.map(id => {
    const a = agent(id), meta = [a.model, a.context == null ? '' : `${a.context}%`].filter(Boolean).join(' ');
    const work = a.state === 'working' ? `${workAge(a.since)} · ${a.step || 'working'}` : a.state === 'blocked' ? `${a.since ? `${workAge(a.since)} · ` : ''}blocked on you` : '';
    return `<button type="button" class="agent ${id === S.agent ? 'on' : ''} ${a.unseen ? 'unread' : ''}" data-agent="${esc(id)}">
      <span class="dot ${esc(a.state)}"></span><span class="name">${esc(id)}${a.unseen ? `<span class="badge">${esc(a.unseen)}</span>` : ''}</span>
      <span class="meta">${esc(meta)}</span>${work ? `<span class="work ${esc(a.state)}">${esc(work)}</span>` : ''}</button>`;
  }).join('')}`).join('') || (S.wasConnected ? '<p class="empty">No agents running.</p>' : '');
  rows.scrollTop = top;
}
function drawTalkHead() {
  $('#talk-head').innerHTML = `<button type="button" class="icon back" data-do="back" title="Agents" aria-label="Agents">${icon('back')}</button>
    <h1>${esc(S.agent || 'Conversation')}</h1><span class="sub">${esc(agent()?.summary)}</span>
    ${S.agent ? `<button type="button" class="icon detailsbtn" data-do="details" title="Show or hide the details" aria-pressed="${S.details}">details</button>
    <button type="button" class="icon" data-do="menu" title="More" aria-label="More">${icon('more')}</button>` : ''}`;
  $('.talk .menu')?.remove();
  if (S.menu) {
    $('#talk-head').insertAdjacentHTML('afterend', `<div class="menu"><button type="button" class="details-toggle" data-do="details">${S.details ? 'Hide' : 'Show'} the details</button>
      <button type="button" class="danger" data-do="stop">Stop ${esc(S.agent)}…</button></div>`);
  }
  $('#composer').hidden = !S.agent;
  $('.talk .seg').hidden = !S.agent;
  $('#details-agent').textContent = S.agent || '';
}
function drawStatus() {
  const lost = S.link === 'lost';
  app.classList.toggle('lost', lost);
  const bar = $('#linkbar'), a = agent();
  bar.className = S.link === 'on' ? '' : S.link;
  bar.textContent = lost ? `Not connected, trying again${S.lastLive ? ` · as of ${clock(S.lastLive)}` : ''}` : S.link === 'back' ? 'Connected again' : '';
  const label = lost ? 'not connected · what you write is kept as a draft' : !S.connected || !a ? '' : !liveAgent() ? 'stopped' :
    a.state === 'working' ? `working ${workAge(a.since)} · ${a.step || 'working'}` : a.state === 'blocked' ? `waiting for your answer${a.since ? ` · ${workAge(a.since)}` : ''}` : 'idle';
  $('#status').innerHTML = label ? `<span class="dot ${S.connected && liveAgent() ? esc(a.state) : 'idle'}"></span>${esc(label)}` : '';
  $('[data-do="send"]').disabled = !!convo()?.sending;
}

const messageTime = m => m.origin ? m.at : (m.sent_at || m.at);
function attachments(m) {
  return (m.images || []).map(i => ({ key: `${m.id}/${i.number}`, label: `Image #${i.number} · ${m.from} · ${clock(messageTime(m))}`,
    url: `/api/pictures/${encodeURIComponent(m.id)}/${encodeURIComponent(i.number)}` }));
}
function namedFiles(m) {
  return (m.files || []).map((file, number) => {
    const stamp = messageTime(m);
    const meta = `${m.from} · ${day(stamp)} · ${clock(stamp)}`;
    const resource = `${encodeURIComponent(m.id)}?path=${encodeURIComponent(file.path)}`;
    return { ...file, key: `${m.id}/file/${number}`, meta, label: `${file.name} · ${meta}`,
      url: `/api/files/${resource}`, documentUrl: `/api/docs/${resource}` };
  });
}
function thumbnail(p) {
  return `<button type="button" class="pic" data-pic="${esc(p.key)}" title="${esc(p.label)}" aria-label="${esc(p.label)}"><img src="${esc(p.url)}" alt="" loading="lazy" draggable="false"></button>`;
}
// Keep the first visible message and its position relative to the viewport, not a pixel
// scrollTop alone: resizing can rewrap any number of messages above it.
let lastScroll;
function scrollPlace() {
  if (!msgs.clientHeight) return null;
  const top = msgs.scrollTop;
  if (atEnd()) return { end: true, top };
  const edge = msgs.getBoundingClientRect().top;
  const anchor = [...msgs.querySelectorAll('.msg')].find(el => el.getBoundingClientRect().bottom > edge);
  return anchor ? { id: anchor.dataset.msg, offset: anchor.getBoundingClientRect().top - edge, top } : { top };
}
function restoreScroll(place) {
  if (!place || !msgs.clientHeight) return;
  if (place.end) return atTail();
  const anchor = place.id && byMsg(place.id);
  if (!anchor) { msgs.scrollTop = place.top; return; }
  const rect = anchor.getBoundingClientRect();
  const offset = Math.max(place.offset, 1 - rect.height);
  msgs.scrollTop += rect.top - msgs.getBoundingClientRect().top - offset;
}
function rememberScroll() { lastScroll = scrollPlace() ?? lastScroll; }
function startNewMark() {
  if (!inConversation() || !agent()?.unseen || S.newMark?.live) return;
  S.newMark = { live: true, snapshot: null };
  queueMessages();
}
function firstNew(all) {
  const mark = S.newMark;
  if (!mark) return;
  let left = mark.live ? agent()?.unseen || 0 : mark.snapshot.count;
  const newest = mark.live ? null : mark.snapshot.newest;
  if (!left) return;
  return all.findLast(m => (!newest || compareIds(m.id, newest) <= 0) &&
    m.from === S.agent && m.to === S.me && !m.firing && --left === 0)?.id;
}
function drawMessages(place = scrollPlace()) {
  const c = convo(), all = messages(), first = firstNew(all);
  let lastDay;
  // Keep thumbnails already fetched by this viewport. The template is inert until it is inserted,
  // so replacing the surrounding rows does not download every private picture again.
  const existing = new Map([...msgs.querySelectorAll('[data-pic]')].map(el => [el.dataset.pic, $('img', el)]));
  const layout = document.createElement('template');
  layout.innerHTML = all.map(m => {
    const stamp = messageTime(m), date = day(stamp), quote = c.messages.get(m.reply_to);
    const dayline = date === lastDay ? '' : `<div class="day">${esc(date)}</div>`;
    lastDay = date;
    const mine = m.from === S.me, picked = m.id === S.picked;
    const unseen = mine && agent()?.untaken.includes(m.id);
    const pictures = attachments(m).map(thumbnail).join('');
    // m.html comes only from the server's Markdown renderer. Escape every other daemon-supplied value.
    return `${dayline}${m.id === first ? '<div class="day new">new</div>' : ''}<div class="msg ${mine ? 'mine' : ''} ${picked ? 'picked' : ''}" data-msg="${esc(m.id)}">
      ${m.reply_to ? `<div class="quote">↳ ${quote ? `${esc(quote.from)}: ${esc(quote.preview)}` : `reply to ${esc(m.reply_to)}`}</div>` : ''}
      <div class="head"><span class="who">${esc(m.from)}</span><span class="when">${esc(clock(stamp))}</span>${unseen ? '<span class="unseen">not yet seen</span>' : ''}<span class="mid">${esc(m.id)}</span></div>
      <div class="body">${m.html}${pictures ? `<div class="pics">${pictures}</div>` : ''}</div>
      ${picked ? '<div class="acts"><button type="button" data-do="reply">Reply<kbd>r</kbd></button><button type="button" data-do="copy">Copy<kbd>y</kbd></button></div>' : ''}</div>`;
  }).join('') || `<p class="empty">${S.agent ? 'No messages yet.' : 'Choose an agent.'}</p>`;
  for (const el of layout.content.querySelectorAll('[data-pic]')) {
    const image = existing.get(el.dataset.pic);
    if (image) el.replaceChildren(image);
  }
  for (const el of layout.content.querySelectorAll('[data-file-number]')) {
    const m = c.messages.get(el.closest('.msg').dataset.msg), n = el.dataset.fileNumber;
    const file = m?.files?.[n];
    if (!file) { el.remove(); continue; }
    el.dataset.namedFile = `${m.id}/file/${n}`;
    el.title = file.path; el.textContent = file.name;
  }
  const restoreMathScroll = keepMath(msgs, layout.content);
  msgs.replaceChildren(layout.content);
  restoreMathScroll?.();
  typesetMath(msgs, render => {
    const place = scrollPlace();
    render();
    restoreScroll(place);
    rememberScroll();
  });
  restoreScroll(place);
  rememberScroll();
}
function queueMessages() {
  if (queueMessages.pending) return;
  queueMessages.pending = requestAnimationFrame(() => { queueMessages.pending = 0; drawMessages(); updatePictures(); watchDetails(); });
}
function reveal(picked = byMsg(S.picked)) {
  if (!picked) return;
  const item = picked.getBoundingClientRect(), view = msgs.getBoundingClientRect(), actions = $('.acts', picked)?.getBoundingClientRect();
  if (actions && actions.bottom > view.bottom) msgs.scrollTop += actions.bottom - view.bottom + 4;
  else if (item.top < view.top && item.bottom <= view.bottom) msgs.scrollTop -= Math.min(view.top - item.top + 4, Math.max(0, view.bottom - item.bottom));
}
msgs.addEventListener('scroll', () => {
  const before = lastScroll?.top;
  rememberScroll();
  checkEnd();
  const c = convo();
  if (c && inTalk() && S.connected && before > msgs.scrollTop && msgs.scrollTop < 24 && c.count >= c.page) {
    c.page += PAGE;
    watchConversation(true);
  }
});

function grow() {
  if (!box.offsetParent) return;
  const pinned = atEnd();
  box.style.height = 'auto'; box.style.height = `${box.scrollHeight}px`;
  if (pinned) atTail();
  rememberScroll();
}
function setBox() {
  box.value = convo()?.text ?? '';
  box.placeholder = S.agent ? `Write to ${S.agent}` : '';
  drawExtras(); grow();
}
function drawExtras() {
  const c = convo(), quoted = c?.messages.get(c.reply), pinned = atEnd();
  const reply = quoted ? `↳ replying to ${quoted.from}: ${quoted.preview}` : `↳ replying to ${c?.reply}`;
  const chips = c?.pictures.map((file, i) => `<div class="draft-picture"><span>${esc(file.name)}</span>
    <button type="button" class="icon" data-do="nopicture" data-picture-index="${i}" title="Remove picture" aria-label="Remove ${esc(file.name)}">${icon('x', 2.2, 18)}</button></div>`).join('');
  $('#composer-extra').innerHTML = (c?.reply ? `<div class="replying"><span>${esc(reply)}</span><button type="button" class="icon" data-do="noreply" title="Not a reply" aria-label="Not a reply">${icon('x', 2.2, 18)}</button></div>` : '') +
    (chips ? `<div class="draft-pictures">${chips}</div>` : '');
  if (pinned) atTail();
  rememberScroll();
}
box.addEventListener('input', () => { if (convo()) convo().text = box.value; grow(); });
box.addEventListener('focus', () => { S.focus = 'talk'; S.menu = false; drawFocus(); drawTalkHead(); });
const mb = bytes => bytes / 1024 ** 2;
function pictureError(pictures) {
  if (!pictures.length) return;
  const { count, each, total } = S.pictureLimits;
  if (pictures.length > count) return `A message can have at most ${count} pictures.`;
  if (pictures.some(file => file.size > each)) return `Each picture can be at most ${mb(each)} MB.`;
  if (pictures.reduce((sum, file) => sum + file.size, 0) > total) return `Pictures in one message can be at most ${mb(total)} MB together.`;
}
$('#file').addEventListener('change', e => {
  const c = convo(), files = [...e.target.files]; e.target.value = '';
  if (!c || !files.length) return;
  const pictures = [...c.pictures, ...files];
  const error = pictureError(pictures);
  if (error) return toast(error);
  c.pictures = pictures; drawExtras();
});
function readPicture(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onerror = () => reject(Error('Cannot read picture'));
    reader.onload = () => resolve(reader.result.split(',', 2)[1]);
    reader.readAsDataURL(file);
  });
}
async function request(path, body, signal) {
  const response = await fetch(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body), signal });
  if (response.status === 401 && path !== '/api/pair') unpaired();
  let value;
  try { value = await response.json(); }
  catch (error) {
    // An unreadable POST reply cannot confirm or refuse an install, regardless of HTTP status.
    throw Object.assign(error, { status: response.status, unreadable: true });
  }
  if (!response.ok) {
    const readable = response.status >= 400 && typeof value?.error === 'string' && value.error.trim() !== '';
    throw Object.assign(Error(readable ? value.error : 'Request refused'), {
      status: response.status, unreadable: !readable, refused: readable && value.refused === true,
    });
  }
  return value;
}
async function send() {
  const c = convo(), id = S.agent;
  if (!c || c.sending || (!c.text.trim() && !c.pictures.length)) return;
  if (!S.connected) return toast('Not connected: kept as a draft, nothing was sent');
  const { text, pictures, reply } = c;
  const error = pictureError(pictures);
  if (error) return toast(error);
  c.sending = true; drawStatus();
  try {
    const encoded = [];
    for (const file of pictures) encoded.push(await readPicture(file));
    if (!S.connected) throw Error('Not connected: kept as a draft, nothing was sent');
    await request('/api/send', { ...(reply ? { reply_to: reply } : { to: id }), body: text.trim(), pictures: encoded });
    if (S.agent === id && S.newMark) { S.newMark = null; queueMessages(); }
    if (c.text === text && c.pictures === pictures && c.reply === reply) {
      c.text = ''; c.pictures = []; c.reply = null;
      if (S.agent === id) { S.picked = null; setBox(); drawMessages({ end: true }); }
    }
  } catch (error) { toast(error.message); }
  finally { c.sending = false; drawStatus(); }
}

function allPictures() {
  return messages().flatMap(m => [...attachments(m), ...namedFiles(m).filter(file => file.kind === 'picture')]);
}
function allArtifacts() {
  return messages().reverse().flatMap(namedFiles).filter(file => file.kind !== 'picture');
}
const artifactLink = (file, label, extra = '') => `<a href="${esc(file.url)}" ${extra}>${label}</a>`;
const artifactName = file => `<b title="${esc(file.path)}">${esc(file.name)}</b><span>${esc(file.meta)}</span>`;
let artifactLayout, documentLoad;
async function loadDocument(file, pane, signal) {
  const body = $('.body', pane), notice = $('.empty', body);
  let response, html;
  try {
    response = await fetch(file.documentUrl, { signal, cache: 'no-store' });
    html = await response.text();
  } catch {
    if (!signal.aborted) notice.textContent = 'Could not read the document.';
    return;
  }
  if (signal.aborted) return;
  if (!response.ok) { notice.textContent = html || 'Could not read the document.'; return; }
  if (response.headers.get('content-type') !== 'text/html; charset=utf-8') {
    notice.textContent = 'The server did not return a document.';
    return;
  }
  // The document endpoint writes only fixed tags and escapes all file-supplied text.
  body.innerHTML = html;
  typesetMath(body, render => {
    const top = pane.scrollTop;
    render(); pane.scrollTop = top;
  });
}
function drawArtifacts(items, shown) {
  const picked = items.find(file => file.key === S.artifact);
  const isDoc = picked?.kind === 'document';
  const preview = isDoc || picked?.kind === 'preview' ? picked : null;
  const open = JSON.stringify([S.agent, picked?.key, preview ? null : items.map(file => file.key)]);
  // Hiding Details is not a new pick. Keep the same node and its scroll position.
  if (!shown && isDoc && S.paired && open === artifactLayout) return;
  const key = shown ? open : null;
  if (key === artifactLayout) return;
  artifactLayout = key;
  documentLoad?.abort(); documentLoad = null;
  artifacts.classList.toggle('preview', shown && !!preview);
  if (!shown) { artifacts.replaceChildren(); return; }
  if (preview) {
    const label = isDoc ? 'Source' : 'Open in a tab';
    artifacts.innerHTML = `<div class="arthead"><button type="button" data-do="artifactlist">‹ All</button><div>${artifactName(preview)}</div>${artifactLink(preview, label, 'target="_blank" rel="noopener noreferrer"')}</div>
      ${isDoc ? '<div class="document"><div class="body"><p class="empty">Loading document…</p></div></div>' : `<iframe sandbox="" title="${esc(preview.name)}" src="${esc(preview.url)}"></iframe>`}`;
    if (isDoc) {
      documentLoad = new AbortController();
      loadDocument(preview, $('.document', artifacts), documentLoad.signal);
    }
    return;
  }
  const top = artifacts.scrollTop;
  artifacts.innerHTML = items.map(file => file.kind === 'download'
    ? `<div class="art download${file === picked ? ' on' : ''}"><div>${artifactName(file)}</div>${artifactLink(file, 'Download', 'download')}</div>`
    : `<button type="button" class="art" data-named-file="${esc(file.key)}">${artifactName(file)}</button>`).join('');
  artifacts.scrollTop = top;
  $('.art.on', artifacts)?.scrollIntoView({ block: 'nearest' });
}
let galleryKeys, galleryAgent;
function updatePictures() {
  const pics = allPictures(), keys = pics.map(p => p.key).join(' ');
  if (keys !== galleryKeys || S.agent !== galleryAgent) {
    const top = S.agent === galleryAgent ? gallery.scrollTop : 0;
    galleryKeys = keys; galleryAgent = S.agent;
    $('#picture-count').textContent = pics.length || '';
    const existing = new Map([...gallery.querySelectorAll('[data-pic]')].map(el => [el.dataset.pic, el]));
    const layout = document.createElement('template');
    layout.innerHTML = pics.length ? `<div class="pics">${pics.map(thumbnail).join('')}</div>` : '<p class="empty">No pictures in the loaded messages.</p>';
    for (const el of layout.content.querySelectorAll('[data-pic]')) {
      const previous = existing.get(el.dataset.pic);
      if (previous) el.replaceWith(previous);
    }
    gallery.replaceChildren(layout.content); gallery.scrollTop = top;
  }
  const i = pics.findIndex(p => p.key === S.viewer);
  viewer.show(pics[i], i, pics.length);
}
const trace = tracePanel($('#trace'), $('#trace-mark'), { follow, readEvents, get, esc, clock });
const usageMeter = $('#usage-meter');
const usage = usagePanel(usageMeter, {
  load: async signal => (await get('/api/usage', signal)).json(),
  changed: () => { if (S.sheet?.kind === 'usage') drawSheet(); },
  closeIcon: icon('x'), esc,
});
const updateMark = $('#update-mark');
const updater = updatePanel(updateMark, {
  look: async signal => (await get('/api/update', signal)).json(),
  status: async signal => (await get('/api/update/status', signal)).json(),
  install: (commit, signal) => request('/api/update/install', { commit }, signal),
  banner: $('#update-result'), bannerText: $('#update-result-line'), bannerStatus: $('#update-result-status'),
  changed: () => { if (S.sheet?.kind === 'update') drawSheet(); },
  closeIcon: icon('x'), esc,
});
$('#update-result-dismiss').addEventListener('click', () => updater.dismiss());
const bell = $('#push-bell');
bell.innerHTML = icon('bell');
const notifications = pushPanel({
  key: async signal => (await get('/api/push/key', signal)).json(),
  subscribe: (value, signal) => request('/api/push/subscribe', value, signal),
  unsubscribe: (value, signal) => request('/api/push/unsubscribe', value, signal),
  changed: () => { if (S.sheet?.kind === 'push') drawSheet(); },
  closeIcon: icon('x'),
});
// The sheets that are drawn again while they are open, each with the button that opens it.
const panels = { usage: [usage, usageMeter], update: [updater, updateMark], push: [notifications, bell] };
let sheetOpener = usageMeter;
function watchDetails() {
  const items = allArtifacts(), visible = threePanes.matches ? S.details : S.screen === 'details';
  $('#artifacts-tab').hidden = !items.length;
  $('#artifact-count').textContent = items.length || '';
  if (!items.length && S.detailView === 'artifacts') S.detailView = 'trace';
  const active = S.detailView === 'trace';
  $('#trace').hidden = !active;
  $('#trace-mark').hidden = !active;
  gallery.hidden = S.detailView !== 'pictures';
  artifacts.hidden = S.detailView !== 'artifacts';
  drawArtifacts(items, S.paired && !artifacts.hidden && visible);
  for (const button of $('.tabs').querySelectorAll('[data-detail-view]')) {
    const selected = button.dataset.detailView === S.detailView;
    button.classList.toggle('on', selected);
    button.setAttribute('aria-pressed', selected);
  }
  trace.watch(S.paired && active && visible ? S.agent : null, liveAgent());
}
function openPicture(key) {
  const screen = entry().d ? S.screen : 'talk', loc = agentHash(S.agent, screen);
  if (!entry().d) history.pushState(where(1, S.agent, screen), '', loc);
  resetSight(); history.pushState(where(2, S.agent, screen, key), '', loc); route();
}
function closePicture() { if (S.viewer) { S.viewer = null; viewer.show(); history.back(); } }
function turnPicture(by) {
  const pics = allPictures(), i = pics.findIndex(p => p.key === S.viewer), next = pics[i + by];
  if (!next) return false;
  history.replaceState(where(2, S.agent, S.screen, next.key), '', agentHash(S.agent, S.screen)); route();
  return true;
}
const viewer = pictureViewer($('#viewer'), { icon, close: closePicture, turn: turnPicture });

const usageButtons = () => [...$('.usage-sheet').querySelectorAll('button')];
function drawSheet() {
  const previous = $('.usage-sheet'), [panel, opener] = panels[S.sheet?.kind] ?? [];
  if (panel) {
    const top = previous?.scrollTop;
    const focus = previous?.contains(document.activeElement) ? document.activeElement.dataset.do : 'close';
    $('#sheet').innerHTML = panel.markup(); sheetOpener = opener;
    if (top != null) $('.usage-sheet').scrollTop = top;
    // A button that is gone (Install, once it was pressed) hands the focus to the first one, Close.
    const buttons = usageButtons();
    (buttons.find(el => el.dataset.do === focus) ?? buttons.at(0))?.focus({ preventScroll: true });
    return;
  }
  const stop = S.sheet?.kind === 'stop' ? S.sheet.id : null;
  $('#sheet').innerHTML = stop ? `<div class="veil" data-do="close"><section class="sheet" role="dialog" aria-modal="true"><h2>Stop ${esc(stop)}?</h2>
    <p>The agent stops now. Its conversation stays.</p><div class="btns"><button type="button" data-do="close">Cancel</button><button type="button" class="danger" data-do="stopped">Stop</button></div></section></div>`
    : S.sheet?.kind === 'help' ? `<div class="veil" data-do="close"><section class="sheet" role="dialog" aria-modal="true"><h2>Keys</h2><dl>
      <dt>h l</dt><dd>move between agents, conversation and details</dd><dt>j k</dt><dd>next and previous agent or message</dd>
      <dt>i Enter</dt><dd>write; Enter sends from the desktop box</dd><dt>Esc</dt><dd>leave the box, let go of a message, close this</dd>
      <dt>r y</dt><dd>reply to or copy the picked message</dd>
      <dt>1 3 4</dt><dd>open Trace, Pictures or Artifacts</dd><dt>t</dt><dd>show details (or hide them in a wide window)</dd><dt>w</dt><dd>give details more room, or less, in a wide window</dd>
      <dt>← → Esc</dt><dd>previous picture, next picture, close</dd><dt>?</dt><dd>this list</dd>
      </dl><div class="btns"><button type="button" data-do="close">Close</button></div></section></div>` : '';
  if (previous) sheetOpener.focus({ preventScroll: true });
}
function pick(id) { S.focus = 'talk'; S.picked = id; S.menu = false; drawFocus(); drawTalkHead(); drawMessages(); reveal(); }
function step(by) {
  if (S.focus === 'agents') {
    const i = S.agents.findIndex(a => a.id === S.agent), next = S.agents[Math.max(0, Math.min(S.agents.length - 1, i + by))];
    if (next) { go(next.id); rows.querySelector('.agent.on')?.scrollIntoView({ block: 'nearest' }); }
  } else if (S.focus === 'talk' && inTalk()) {
    const all = messages().filter(m => !m.notice), i = all.findIndex(m => m.id === S.picked);
    const next = all[i < 0 ? all.length - 1 : Math.max(0, Math.min(all.length - 1, i + by))];
    if (next) pick(next.id);
  }
}
function movePane(by) {
  const panes = threePanes.matches && !S.details ? paneOrder.slice(0, 2) : paneOrder;
  const next = panes[panes.indexOf(S.focus) + by];
  if (!next || (next !== 'agents' && !S.agent)) return;
  if (next === 'agents' && onePane.matches) return actions.back();
  if (next === 'talk' && !inTalk()) return go(S.agent);
  if (next === 'details' && !threePanes.matches) return go(S.agent, 'details');
  S.focus = next; drawFocus();
}
const actions = {
  back() { if (entry().d) history.back(); },
  talk() { if (S.agent) go(S.agent); },
  showdetails() {
    if (!S.agent) return;
    if (threePanes.matches) setDetails(true); else go(S.agent, 'details');
  },
  detailview(button) { showDetailView(button.dataset.detailView); },
  artifactlist() { S.artifact = null; watchDetails(); },
  details() {
    if (!threePanes.matches) return actions.showdetails();
    if (S.agent) setDetails(!S.details, S.focus === 'details' ? 'talk' : S.focus);
  },
  room() {
    if (!S.agent || !threePanes.matches) return;
    S.room = !S.room; setDetails(true);
    const button = $('.widebtn'), label = S.room ? 'Give the conversation its room back' : 'Give the details more room';
    button.textContent = S.room ? '⇥' : '⇤'; button.title = label;
    button.setAttribute('aria-label', label); button.setAttribute('aria-pressed', S.room);
  },
  help() { S.sheet = { kind: 'help' }; drawSheet(); checkEnd(); },
  usage() { S.sheet = { kind: 'usage' }; drawSheet(); checkEnd(); usage.open(); },
  refreshusage() { usage.refresh(); },
  update() { S.sheet = { kind: 'update' }; drawSheet(); checkEnd(); updater.open(); },
  updatelook() { updater.look(); },
  updateask() { updater.ask(); },
  updatecancel() { updater.cancel(); },
  updateinstall() { updater.confirm(); },
  push() { S.sheet = { kind: 'push' }; drawSheet(); checkEnd(); notifications.open(); },
  pushswitch() { notifications.toggle(); },
  close() { S.sheet = null; drawSheet(); },
  menu() { S.menu = !S.menu; drawTalkHead(); },
  stop() {
    S.menu = false; drawTalkHead();
    if (!S.connected) return toast('Not connected: nothing can be stopped from here');
    if (!liveAgent()) return;
    S.sheet = { kind: 'stop', id: S.agent }; drawSheet(); checkEnd();
  },
  async stopped() {
    const id = S.sheet?.id; actions.close();
    if (!id || !S.connected) return toast('Not connected: nothing can be stopped from here');
    try { await request('/api/stop', { id }); toast(`${id} stopped`); }
    catch (error) { toast(error.message); }
  },
  picture() { $('#file').click(); },
  nopicture(button) {
    const c = convo(), index = Number(button.dataset.pictureIndex);
    if (c) { c.pictures = c.pictures.filter((_, i) => i !== index); drawExtras(); }
  },
  send,
  reply() { if (S.picked && convo()) { convo().reply = S.picked; pick(null); drawExtras(); box.focus({ preventScroll: true }); } },
  noreply() { if (convo()) { convo().reply = null; drawExtras(); } },
  async copy() {
    const picked = convo()?.messages.get(S.picked);
    if (!picked) return;
    try { await navigator.clipboard.writeText(picked.body); toast(`Copied ${picked.id}`); pick(null); }
    catch (_) { toast('Could not copy'); }
  },
};
function showDetailView(view, key = null) {
  if (view === 'artifacts' && $('#artifacts-tab').hidden) return;
  S.detailView = view;
  if (view === 'artifacts') S.artifact = key;
  actions.showdetails();
}
function openNamedFile(key) {
  if (allArtifacts().some(file => file.key === key)) return showDetailView('artifacts', key);
  if (allPictures().some(file => file.key === key)) {
    showDetailView('pictures');
    openPicture(key);
  }
}
app.addEventListener('click', e => {
  const act = e.target.closest('[data-do]');
  if (act) { if (act.classList.contains('veil') && e.target !== act) return; return actions[act.dataset.do]?.(act); }
  const a = e.target.closest('[data-agent]');
  if (a) return pickAgent(a.dataset.agent);
  const file = e.target.closest('[data-named-file]');
  if (file) return openNamedFile(file.dataset.namedFile);
  const pic = e.target.closest('[data-pic]');
  if (pic) {
    if (pic.closest('.details')) S.focus = 'details';
    return openPicture(pic.dataset.pic);
  }
  if (e.target.closest('a')) return;
  const m = e.target.closest('[data-msg]');
  if (m && !String(getSelection()) && !convo()?.messages.get(m.dataset.msg)?.notice) return pick(S.picked === m.dataset.msg ? null : m.dataset.msg);
  const pane = e.target.closest('.pane');
  if (pane && e.target !== box) { S.focus = paneOrder.find(name => pane.classList.contains(name)); S.menu = false; drawFocus(); drawTalkHead(); }
});
app.addEventListener('mousedown', e => {
  if (e.target.closest('.composer button') || (touch.matches && document.activeElement === box && e.target.closest('.msg') && !e.target.closest('a'))) e.preventDefault();
});
addEventListener('keydown', e => {
  if (!S.paired || e.isComposing) return;
  const k = e.key, typing = e.target === box;
  if (S.viewer) {
    if (k === 'Escape') closePicture(); else if (k === 'ArrowLeft') viewer.go(-1); else if (k === 'ArrowRight') viewer.go(1);
    return;
  }
  if (k === 'Escape') {
    if (S.sheet || S.menu) { actions.close(); S.menu = false; drawTalkHead(); }
    else if (typing) box.blur();
    else if (inTalk() && (S.picked || convo()?.reply)) { pick(null); actions.noreply(); }
    return;
  }
  if (k === 'Tab' && panels[S.sheet?.kind] && !e.ctrlKey && !e.metaKey && !e.altKey) {
    const buttons = usageButtons(), at = buttons.indexOf(document.activeElement);
    const next = buttons[at + (e.shiftKey ? -1 : 1)] ?? buttons.at(e.shiftKey ? -1 : 0);
    e.preventDefault();
    next?.focus();
    return;
  }
  if (typing) { if (k === 'Enter' && !e.shiftKey && !touch.matches) { e.preventDefault(); send(); } return; }
  if (e.ctrlKey || e.metaKey || e.altKey || S.sheet) return;
  if (k === 'j' || k === 'k') step(k === 'j' ? 1 : -1);
  else if (k === 'h' || k === 'l') movePane(k === 'l' ? 1 : -1);
  else if ((k === 'i' || k === 'Enter') && S.agent && (k === 'i' || e.target.tagName !== 'BUTTON')) {
    e.preventDefault(); if (!inTalk()) go(S.agent); box.focus({ preventScroll: true });
  } else if (k === 'r' && inTalk()) actions.reply();
  else if (k === 'y' && inTalk()) actions.copy();
  else if (k === '1') showDetailView('trace');
  else if (k === '3') showDetailView('pictures');
  else if (k === '4') showDetailView('artifacts');
  else if (k === 't') actions.details();
  else if (k === 'w') actions.room();
  else if (k === '?') actions.help();
});
const viewport = window.visualViewport;
let lastViewport = { folded: onePane.matches, wide: threePanes.matches };
function resizeViewport(revealOpening) {
  if (document.hidden) return;
  // Fit the shell to what is visible, regardless of why it changed. At pinch zoom,
  // let the browser pan over the layout instead of reflowing it under the gesture.
  const height = viewport?.scale === 1 ? viewport.height : 0;
  const top = height > 0 ? viewport.offsetTop : 0;
  const width = innerWidth, layoutHeight = innerHeight, folded = onePane.matches, wide = threePanes.matches;
  const overlay = height > 0 && touch.matches && layoutHeight - height > 80;
  const before = lastViewport;
  if (height === before.height && top === before.top && width === before.width &&
      layoutHeight === before.layoutHeight && folded === before.folded && wide === before.wide && overlay === before.overlay) return;
  lastViewport = { height, top, width, layoutHeight, folded, wide, overlay };
  const place = lastScroll;
  if (height !== before.height) document.body.style.setProperty('--visible-height', height ? `${height}px` : '');
  if (top !== before.top) document.body.style.setProperty('--visible-top', top ? `${top}px` : '');
  if (folded !== before.folded || wide !== before.wide) {
    if (!folded && before.folded && S.screen === 'agents') startNewMark();
    if (wide && S.screen === 'details') S.details = true;
    if (folded) S.focus = S.screen;
    else if (!wide && S.screen === 'details') S.focus = 'details';
    else if (S.focus === 'details' && !(wide && S.details)) S.focus = 'talk';
    if (!inTalk()) box.blur();
    drawFocus(); resetSight(); watchConversation();
  }
  grow();
  // A likely keyboard opening can reveal the conversation tail or picked message.
  // It is a scroll decision only; it never decides how much screen we can use.
  if (revealOpening && overlay && !before.overlay && document.activeElement === box) {
    if (S.picked) reveal(); else atTail();
  } else restoreScroll(place);
  rememberScroll(); checkEnd();
}
let viewportFrame = null, revealOnResize = false, resumeTimer;
function queueViewport(event) {
  if (document.hidden) return;
  // Window and visual viewport events can describe the same change. Fit the
  // latest geometry once per frame, keeping any request to reveal on resize.
  revealOnResize ||= event?.type === 'resize';
  if (viewportFrame !== null) return;
  viewportFrame = requestAnimationFrame(() => {
    viewportFrame = null;
    const revealOpening = revealOnResize;
    revealOnResize = false;
    resizeViewport(revealOpening);
  });
}
function resumeViewport() {
  if (document.hidden) return;
  queueViewport();
  // Mobile viewport metrics can settle after foregrounding without another resize.
  clearTimeout(resumeTimer);
  resumeTimer = setTimeout(queueViewport, 250);
}
addEventListener('resize', queueViewport);
viewport?.addEventListener('resize', queueViewport);
viewport?.addEventListener('scroll', queueViewport);
// A press can recover a quiet viewport change even after the resume retry.
addEventListener('pointerdown', queueViewport, { capture: true, passive: true });
addEventListener('pageshow', resumeViewport);
addEventListener('focus', resumeViewport);
queueViewport();

// The count means the newest message has not been seen at the end, not that every older row was read.
let wasWatching = false;
function watchingEnd() {
  if (document.hidden || !inTalk() || !S.paired || S.sheet || S.viewer || !S.connected || !msgs.clientHeight || !atEnd()) return false;
  const item = msgs.lastElementChild;
  if (!item?.dataset.msg) return true;
  const view = msgs.getBoundingClientRect(), r = item.getBoundingClientRect();
  return r.bottom > view.top && r.top < view.bottom;
}
function checkEnd() {
  const watching = watchingEnd();
  if (!watching) {
    resetSight();
    if (wasWatching) startNewMark();
  }
  wasWatching = watching;
  return watching;
}
function resetSight() {
  const c = convo();
  if (c) c.endSince = null;
}
function seen() {
  const c = convo(), unread = agent()?.unseen;
  if (!checkEnd()) return;
  if (!c || !unread) return resetSight();
  const newest = msgs.lastElementChild?.dataset.msg;
  if (!newest) return resetSight();
  if (c.seen === newest) return;
  const now = performance.now();
  if (c.endSince?.id !== newest) { c.endSince = { id: newest, at: now }; return; }
  if (now - c.endSince.at < 2000) return;
  // Live counts can be ahead of the history feed. Only pin a boundary when we clear the count.
  const mark = S.newMark, snapshot = mark?.live ? { count: unread, newest } : null;
  if (snapshot) mark.snapshot = snapshot;
  c.seen = newest;
  request('/api/seen', { with: S.agent, up_to: newest }).catch(() => {
    if (c.seen === newest) { c.seen = null; c.endSince = null; }
    if (snapshot && S.newMark === mark && mark.snapshot === snapshot) {
      mark.snapshot = null;
      if (!mark.live) { S.newMark = null; queueMessages(); }
    }
  });
}
setInterval(seen, 250);
document.addEventListener('visibilitychange', () => {
  if (document.hidden) { revealOnResize = false; checkEnd(); }
  else resumeViewport();
});
setInterval(() => { if (S.paired && !document.hidden) drawStatus(); }, 1000);

function showPairing(message = '') {
  S.paired = false; connected(false);
  clearTimeout(firstStatusTimer);
  S.link = 'on'; S.wasConnected = false; S.lastLive = null;
  unfollowStatus?.(); unfollowStatus = null; watchConversation(); watchDetails();
  if (panels[S.sheet?.kind]) actions.close();
  usage.clear(); updater.clear(); notifications.clear();
  stage.hidden = true; $('#pairing').hidden = false; $('#pair-form').hidden = false; $('#pair-status').textContent = message;
  S.viewer = null; viewer.show();
}
function unpaired() {
  showPairing();
  notifications.retire();
}
async function session() {
  const response = await fetch('/api/session', { cache: 'no-store' });
  if (!response.ok) throw Error('This browser cannot access atm.');
  if (!await response.json()) { unpaired(); return false; }
  if (!S.paired) {
    S.paired = true; $('#pairing').hidden = true; stage.hidden = false; route(); startStatus(); usage.start(); updater.start();
  }
  return true;
}
$('#pair-form').addEventListener('submit', async e => {
  e.preventDefault();
  const button = $('button', e.target), input = $('#code');
  button.disabled = true;
  try {
    await request('/api/pair', { code: input.value });
    input.value = '';
    if (!await session()) throw Error('This browser did not keep the Secure cookie.');
  } catch (error) { $('#pair-status').textContent = error.message; }
  finally { button.disabled = false; }
});
session().catch(error => showPairing(error.message));
