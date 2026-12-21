const text = {
  checking: 'Checking notifications…',
  on: 'Notifications are on for this device.',
  off: 'Notifications are off.',
  unsupported: 'This browser cannot receive notifications for this page. On an iPhone or iPad: Add this page to your home screen first (Share, then Add to Home Screen), then open it from there.',
  blocked: "Notifications are blocked for this page in the phone's settings.",
  refused: 'The server refused this push service address.',
};
const privacy = "Notifications travel through your phone maker's push service (Apple or Google). It sees when one arrives, not what it says.";
const decodeKey = encoded => Uint8Array.from(atob(encoded.replaceAll('-', '+').replaceAll('_', '/')), c => c.charCodeAt(0));

export function pushPanel({ key, subscribe, unsubscribe, changed, closeIcon }) {
  let state = 'checking', pending, manager, current, serverKey, retiring, failed = false;

  async function work(action) {
    if (pending) return;
    const task = pending = new AbortController(), { signal } = task;
    failed = false;
    try {
      const result = action(signal);
      changed();
      await result;
    } catch {
      if (!signal.aborted) failed = true;
    } finally {
      if (pending === task) { pending = null; changed(); }
    }
  }

  function open() {
    return work(async signal => {
      state = 'checking';
      await retiring;
      signal.throwIfAborted();
      const worker = globalThis.navigator?.serviceWorker;
      if (!worker || !globalThis.PushManager || !globalThis.Notification || navigator.standalone === false) {
        state = 'unsupported'; return;
      }
      if (Notification.permission === 'denied') { state = 'blocked'; return; }
      await worker.register('/sw.js');
      const registration = await worker.ready;
      signal.throwIfAborted();
      const found = await registration.pushManager.getSubscription();
      signal.throwIfAborted();
      if (!found) {
        // Have the key ready before the tap; mobile browsers require a user gesture.
        const encoded = await key(signal);
        signal.throwIfAborted();
        serverKey = decodeKey(encoded);
      }
      manager = registration.pushManager;
      current = found;
      state = current ? 'on' : 'off';
    });
  }

  function toggle() {
    if (state !== 'on' && state !== 'off') return;
    return work(async signal => {
      if (state === 'on') {
        const local = current;
        await unsubscribe({ endpoint: local.endpoint }, signal);
        await local.unsubscribe();
        signal.throwIfAborted();
        current = null;
        if (!serverKey) {
          state = 'checking';
          const encoded = await key(signal);
          signal.throwIfAborted();
          serverKey = decodeKey(encoded);
        }
        state = 'off'; return;
      }
      const permission = await Notification.requestPermission();
      signal.throwIfAborted();
      if (permission === 'denied') { state = 'blocked'; return; }
      if (permission !== 'granted') return;
      const local = await manager.subscribe({ userVisibleOnly: true, applicationServerKey: serverKey });
      try {
        signal.throwIfAborted();
        await subscribe(local.toJSON(), signal);
        signal.throwIfAborted();
      } catch (error) {
        // Do not leave a browser subscription on after the server refused it.
        await local.unsubscribe().catch(() => {});
        if (!signal.aborted && error?.status === 400 && error.message === 'push service address is not allowed') {
          state = 'refused'; return;
        }
        throw error;
      }
      current = local;
      state = 'on';
    });
  }

  return {
    open, toggle,
    retire() {
      // The server has already forgotten this pairing. Retire an existing browser handle
      // too, so re-pairing does not appear to restore notifications. Don't install a worker here.
      const worker = globalThis.navigator?.serviceWorker;
      if (!worker) return;
      retiring ??= worker.getRegistration('/').then(async registration => {
        const local = await registration?.pushManager?.getSubscription();
        await local?.unsubscribe();
      }).catch(() => {}).finally(() => { retiring = null; });
      return retiring;
    },
    clear() {
      pending?.abort(); pending = null;
      manager = null; current = null; serverKey = null; state = 'checking'; failed = false;
    },
    markup() {
      const action = state === 'on' ? 'Turn off' : state === 'off' ? 'Turn on' : '';
      const button = action ? `<div class="btns"><button type="button" data-do="pushswitch" aria-disabled="${!!pending}">${action}</button></div>` : '';
      const message = failed && state === 'checking' ? 'Could not check notifications. Close this sheet and try again.' : text[state];
      return `<div class="veil" data-do="close"><section class="sheet usage-sheet push-sheet" role="dialog" aria-modal="true" aria-labelledby="push-title">
        <header><h2 id="push-title">Notifications</h2><button type="button" class="icon" data-do="close" aria-label="Close">${closeIcon}</button></header>
        <p role="status">${message}</p>${failed && action ? '<p role="alert">Could not change notifications. Try again.</p>' : ''}
        ${state === 'off' ? `<p>${privacy}</p>` : ''}${button}</section></div>`;
    },
  };
}
