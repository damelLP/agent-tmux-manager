import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, launch, openChannel, openThread, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});

const phone={viewport:{width:390,height:844},hasTouch:true,isMobile:true};
const desktop={viewport:{width:1280,height:844}};
const a='demo', b='demo/chief+owner';
const current=page=>page.evaluate(()=>({view:history.state?.view,depth:history.state?.depth,post:history.state?.post}));
const conversation=(page,channel)=>dom(page,`#app[data-pane=channel] #channels [data-channel="${channel}"][aria-current=true]`);
const home=page=>dom(page,'#app[data-pane=home]');
function storedView(page,pane,channel) {
  return page.evaluate(({pane,channel})=>new Promise(done=>{
    const check=()=>{
      const view=history.state?.view;
      if(view?.pane===pane&&(channel===undefined||view.channel===channel)) {removeEventListener('popstate',check);done();}
    };
    addEventListener('popstate',check);check();
  }),{pane,channel});
}
// Back from a conversation is two moves: the slot below, then the rewind to the Home slot.
async function atHome(page) {
  await storedView(page,'home');await home(page);
  expect(await current(page)).toMatchObject({view:{pane:'home'},depth:0});
}
// Deliver the payloads the real service worker sends to its foreground client, in one task.
const notice=(page,...routes)=>page.evaluate(routes=>{
  for(const notice of routes) navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice}}));
},routes);
async function openWithPreviousPage(page,server) {
  const prior=`${server.origin}/before-chat`;
  await page.route(prior,r=>r.fulfill({contentType:'text/html',body:'<title>Before chat</title>'}));
  await page.goto(prior);
  await openChannel(page,server,a);
  return prior;
}
// Resolves once history rests at Home, or says so if the page before the app was reached instead.
const landing=(page,prior)=>Promise.race([
  page.waitForURL(prior).then(()=>'left the app',()=>new Promise(()=>{})),
  storedView(page,'home').then(()=>'home',()=>'left the app')]);

test.each(['app','browser'])('phone %s Back after a second chat notification goes straight to Home',back=>withChat(browser,async(page,server)=>{
  const prior=await openWithPreviousPage(page,server);
  expect(await page.evaluate(()=>matchMedia('(max-width: 599px) and (pointer: coarse)').matches)).toBe(true);
  expect(await page.locator('#channels').isVisible()).toBe(false);
  expect(await page.locator('#open-picker').isVisible()).toBe(false);
  await notice(page,`c=${encodeURIComponent(b)}`);
  await conversation(page,b);await storedView(page,'channel',b);
  if(back==='app') await page.locator('#home-back').tap();else await page.goBack();
  await atHome(page);
  await page.goBack();expect(page.url()).toBe(prior);
},phone));

async function reloadInPlace(page) {
  const before=await current(page);
  await page.reload();await dom(page,'#app[data-phase=live]');
  expect(await current(page)).toEqual(before);
}
async function backFromNotifiedChat(page) {
  await page.goBack();
  // Wait for either landing; on phone, the Home pane can render before the rewind finishes.
  await dom(page,`#app[data-pane=home], #app[data-pane=channel] #channels [data-channel="${a}"][aria-current=true]`);
  if(await page.locator('#app[data-pane=home]').count()) await storedView(page,'home');
  return current(page);
}

test.each([
  ['phone','folds Back to the chat list',phone,{view:{pane:'home'},depth:0}],
  ['desktop','steps Back to the previous chat',desktop,{view:{pane:'channel',channel:a},depth:1}],
])('%s reload of a notified chat %s',(_layout,_behavior,options,expected)=>withChat(browser,async(page,server)=>{
  const prior=await openWithPreviousPage(page,server);
  await conversation(page,a);
  await notice(page,`c=${encodeURIComponent(b)}`);await conversation(page,b);
  expect(await current(page)).toMatchObject({view:{pane:'channel',channel:b},depth:2});
  await reloadInPlace(page);await conversation(page,b);
  expect(await backFromNotifiedChat(page)).toMatchObject(expected);
  if(options.hasTouch) {await page.goBack();expect(page.url()).toBe(prior);}
},options));

test('phone reload of an open thread closes it on Back, then folds to the chat list',()=>withChat(browser,async(page,server)=>{
  const head=server.fake.inject(b,'Thread before reload');
  const reply=server.fake.inject(b,'Reply before reload',{thread:head.id});
  await openWithPreviousPage(page,server);
  await notice(page,`c=${encodeURIComponent(b)}`);await conversation(page,b);
  await openThread(page,head.id);await waitForPost(page,reply.id,'replies');
  expect(await current(page)).toMatchObject({view:{pane:'thread',channel:b,thread:head.id},depth:3});
  await reloadInPlace(page);await waitForPost(page,reply.id,'replies');
  await page.goBack();await conversation(page,b);
  expect(await current(page)).toMatchObject({view:{pane:'channel',channel:b},depth:2});
  expect(await backFromNotifiedChat(page)).toMatchObject({view:{pane:'home'},depth:0});
},phone));

test('phone Back closes a thread and details before the conversation',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject(a,'Thread root'), reply=server.fake.inject(a,'Thread reply',{thread:root.id});
  await openChannel(page,server,a);await openThread(page,root.id);await waitForPost(page,reply.id,'replies');
  await page.locator('#thread-back').tap();await conversation(page,a);
  await page.locator('#open-details').tap();await dom(page,'#app[data-pane=details]');
  await page.goBack();await conversation(page,a);
  await page.locator('#home-back').tap();await home(page);
  await page.locator(`#channels [data-channel="${b}"]`).tap();await conversation(page,b);
  await page.goBack();await home(page);
},phone));

test('phone thread notification: Back closes the thread, then passes the previous chat and its details',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject(b,'New chat thread root');
  const reply=server.fake.inject(b,'New chat thread reply',{thread:root.id});
  const prior=await openWithPreviousPage(page,server);
  await page.locator('#open-details').tap();await dom(page,'#app[data-pane=details]');
  await notice(page,`c=${encodeURIComponent(b)}&t=${root.id}`);
  await dom(page,'#app[data-pane=thread]');await waitForPost(page,reply.id,'replies');
  await storedView(page,'thread',b);await page.goBack();await conversation(page,b);
  await page.goBack();await atHome(page);
  await page.goBack();expect(page.url()).toBe(prior);
},phone));

test('phone decision link from settings keeps the linked post and Back passes Settings',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject(b,'A question in a different chat',{kind:'question'});
  const decision=server.fake.ask(post.body,false,{channel:b,post_id:post.id});
  await openChannel(page,server,a);
  await page.goBack();await home(page);
  await page.locator('#open-settings').tap();await dom(page,'#app[data-pane=settings]');
  await notice(page,`d=${decision}`);await conversation(page,b);await storedView(page,'channel',b);
  await dom(page,`#posts article[data-post-id="${post.id}"][data-focus=true]`);
  expect(await current(page)).toMatchObject({view:{pane:'channel',channel:b},post:post.id});
  await page.goBack();await atHome(page);
},phone));

test('phone Back after two notifications in one task goes straight to Home',()=>withChat(browser,async(page,server)=>{
  server.fake.directory();
  const prior=await openWithPreviousPage(page,server);
  await notice(page,`c=${encodeURIComponent(b)}`,'c=learning');
  await conversation(page,'learning');await storedView(page,'channel','learning');
  await page.goBack();await atHome(page);
  await page.goBack();expect(page.url()).toBe(prior);
},phone));

// A Back that overlaps a notification must not add up to a move out of the app.
const races={
  'a notification, then Back in the same task':{order:'notice-back'},
  'Back in flight, then a notification':{order:'back-notice'},
  'Back from an open thread in flight, then a notification':{order:'back-notice',thread:true},
};
test.each(Object.entries(races))('phone %s ends at Home inside the app',(_name,{order,thread})=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject(a,'Thread root'), reply=server.fake.inject(a,'Thread reply',{thread:root.id});
  const prior=await openWithPreviousPage(page,server);await conversation(page,a);
  if(thread) {await openThread(page,root.id);await waitForPost(page,reply.id,'replies');await storedView(page,'thread',a);}
  const landed=landing(page,prior);
  await page.evaluate(([route,order])=>{
    const tell=()=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:route}}));
    if(order==='notice-back') {tell();history.back();} else {history.back();tell();}
  },[`c=${encodeURIComponent(b)}`,order]);
  expect(await landed).toBe('home');
  await atHome(page);
  await page.goBack();expect(page.url()).toBe(prior);
},phone));

test('desktop keeps both chats on Back',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server,a);
  await page.locator(`#channels [data-channel="${b}"]`).click();await conversation(page,b);
  expect(await current(page)).toMatchObject({view:{pane:'channel',channel:b},depth:2});
  await page.goBack();await conversation(page,a);
},desktop));

const tablet={...phone,viewport:{width:820,height:1000}};
test('tablet keeps both chats on Back',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server,a);await notice(page,`c=${encodeURIComponent(b)}`);await conversation(page,b);
  expect(await current(page)).toMatchObject({view:{pane:'channel',channel:b},depth:2});
  await page.goBack();await conversation(page,a);
},tablet));

test('Back in phone layout skips chats opened before folding from tablet layout',()=>withChat(browser,async(page,server)=>{
  const prior=await openWithPreviousPage(page,server);
  await notice(page,`c=${encodeURIComponent(b)}`);await conversation(page,b);
  expect(await current(page)).toMatchObject({view:{pane:'channel',channel:b},depth:2});
  await page.setViewportSize(phone.viewport);
  expect(await page.evaluate(()=>matchMedia('(max-width: 599px) and (pointer: coarse)').matches)).toBe(true);
  await page.goBack();await atHome(page);
  // One more Back leaves: the fold rewound to the real Home slot instead of writing a second one.
  await page.goBack();expect(page.url()).toBe(prior);
},tablet));
