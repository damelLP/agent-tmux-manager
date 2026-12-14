const agentName = name => typeof name === 'string' && /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(name) ? name : null;

self.addEventListener('push', event => {
  let agent = null;
  try { agent = agentName(event.data?.json()?.agent); } catch { /* Still show a notification. */ }
  const title = agent ?? 'atm';
  event.waitUntil(self.registration.showNotification(title, {
    body: 'New message', tag: title, renotify: true, icon: '/icon-192.png', data: { agent },
  }));
});

async function openConversation(agent) {
  const root = new URL('/', self.location.origin);
  const windows = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
  const page = windows.find(client => {
    const url = new URL(client.url);
    return url.origin === root.origin && url.pathname === root.pathname;
  });
  if (page) {
    try {
      await page.focus();
      // The app keeps its own history entries and conversation state. Let it route rather
      // than replacing the URL of an open page (which could also discard drafts).
      if (agent) page.postMessage({ type: 'push-open', agent });
      return;
    } catch { /* The tab can close in the meantime. Open a new one below. */ }
  }
  if (agent) root.hash = '#/' + encodeURIComponent(agent);
  await self.clients.openWindow(root.href);
}

self.addEventListener('notificationclick', event => {
  event.notification.close();
  event.waitUntil(openConversation(agentName(event.notification.data?.agent)));
});
