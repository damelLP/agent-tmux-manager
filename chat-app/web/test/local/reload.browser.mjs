import {afterAll,beforeAll,expect,test} from 'vitest';
import {dom,launch,openChannel,openThread,postSelector,waitForPost,withChat} from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});

const phone={viewport:{width:390,height:844},hasTouch:true,isMobile:true};
const desktop={viewport:{width:1280,height:844}};
const dm='demo/lead+owner', cache='atm-chat-display-1';
const entry=page=>page.evaluate(()=>history.state);
const pane=page=>page.locator('#app').getAttribute('data-pane');
const live=page=>dom(page,'#app[data-phase=live]');
const root=page=>page.waitForFunction(()=>history.state?.depth===0);
const rail=(page,channel)=>page.locator(`#channels [data-channel="${channel}"]`);
const worker=page=>page.evaluate(async()=>{
  const sw=navigator.serviceWorker;
  await sw.ready;
  if(!sw.controller) await new Promise(done=>sw.addEventListener('controllerchange',done,{once:true}));
});
async function reloadLive(page) {await page.reload();await live(page);}

for(const [label,options] of [['phone',phone],['desktop',desktop]]) {
  test.each([['channel','demo',false],['DM',dm,false],['thread','demo',true]])(
    `ordinary reload keeps the %s slot on ${label} and Back reaches Home then exits`,(_kind,channel,inThread)=>withChat(browser,async(page,server)=>{
      const earlier=`${server.origin}/earlier`;
      await page.route(earlier,r=>r.fulfill({contentType:'text/html',body:'<a href="/">Launch chat</a>'}));
      const head=server.fake.inject(channel,'Conversation before reload');
      const reply=inThread?server.fake.inject(channel,'Original thread reply',{thread:head.id}):undefined;
      await page.goto(earlier);await page.getByRole('link',{name:'Launch chat'}).click();await live(page);
      const appRoot=await entry(page), row=rail(page,channel);
      await (options.hasTouch?row.tap():row.click());await waitForPost(page,head.id);
      const parent=await entry(page);
      expect(parent).toMatchObject({depth:1,view:{pane:'channel',channel}});
      if(reply) {await openThread(page,head.id);await waitForPost(page,reply.id,'replies');}
      const prior=await entry(page);
      if(reply) expect(prior).toMatchObject({depth:2,view:{pane:'thread',channel,thread:head.id}});
      await reloadLive(page);
      expect(await pane(page)).toBe(inThread?'thread':'channel');
      expect(await entry(page)).toEqual(prior);
      const shown=reply??head;
      expect(await page.locator(postSelector(shown.id,inThread?'replies':'posts')).isVisible()).toBe(true);
      if(reply) {await page.goBack();await dom(page,'#app[data-pane=channel]');expect(await entry(page)).toEqual(parent);}
      await page.goBack();await dom(page,'#app[data-pane=home]');
      expect(await entry(page)).toMatchObject({depth:0,run:appRoot.run,view:{pane:'home'}});
      await page.goBack();expect(page.url()).toBe(earlier);
    },options));
}

test('an online reload can read a listed channel with no display snapshot',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject(dm,'Not using the display snapshot');
  await openChannel(page,server,dm);await waitForPost(page,post.id);
  const prior=await entry(page);await page.evaluate(key=>localStorage.removeItem(key),cache);
  await reloadLive(page);
  expect(await pane(page)).toBe('channel');expect(await entry(page)).toEqual(prior);
  expect(await page.locator(postSelector(post.id)).isVisible()).toBe(true);
},phone));

test.each([['phone',phone],['desktop',desktop]])('an online reload without a cached thread root opens its DM and Back reaches Home (%s)',(_label,options)=>withChat(browser,async(page,server)=>{
  const earlier=`${server.origin}/earlier`;
  await page.route(earlier,r=>r.fulfill({contentType:'text/html',body:'<a href="/">Launch chat</a>'}));
  const head=server.fake.inject(dm,'Thread root before the display snapshot is cleared');
  const reply=server.fake.inject(dm,'Reply before reload',{thread:head.id});
  await page.goto(earlier);await page.getByRole('link',{name:'Launch chat'}).click();await live(page);
  const row=rail(page,dm);
  await (options.hasTouch?row.tap():row.click());await waitForPost(page,head.id);
  const parent=await entry(page);
  await openThread(page,head.id);await waitForPost(page,reply.id,'replies');
  const thread=await entry(page);
  expect(thread.view).toMatchObject({pane:'thread',channel:dm,thread:head.id});
  // A late reply can rewrite the snapshot in the old page. Clear it before the reloaded app starts.
  await page.addInitScript(key=>{
    if(performance.getEntriesByType('navigation')[0]?.type==='reload') localStorage.removeItem(key);
  },cache);
  const late=server.fake.inject(dm,'Reply delivered just before reload',{thread:head.id});
  await waitForPost(page,late.id,'replies');
  await reloadLive(page);
  expect(await pane(page)).toBe('channel');
  expect(await entry(page)).toMatchObject({id:thread.id,run:thread.run,view:{pane:'channel',channel:dm}});
  expect(await page.locator(postSelector(head.id)).isVisible()).toBe(true);
  expect(await page.locator(postSelector(reply.id,'replies')).count()).toBe(0);
  // Desktop visits the original DM entry; phone Back skips it and reaches Home.
  if(!options.hasTouch) {await page.goBack();expect(await entry(page)).toEqual(parent);}
  await page.goBack();await dom(page,'#app[data-pane=home]');
  expect(await entry(page)).toMatchObject({depth:0,run:parent.run,view:{pane:'home'}});
  await page.goBack();expect(page.url()).toBe(earlier);
},options));

test('reload keeps an open DM thread whose fetched root was not in the timeline',()=>withChat(browser,async(page,server)=>{
  const head=server.fake.inject(dm,'Old thread root found by link');
  for(let i=0;i<55;i++) server.fake.inject(dm,`Newer DM post ${i+1}`);
  const reply=server.fake.inject(dm,'DM thread reply before reload',{thread:head.id});
  await page.goto(`${server.origin}/#${new URLSearchParams({c:dm,t:head.id})}`);
  await waitForPost(page,reply.id,'replies');await live(page);
  expect(await page.locator(postSelector(head.id)).count()).toBe(0);
  const prior=await entry(page);
  await reloadLive(page);
  expect(await pane(page)).toBe('thread');expect(await entry(page)).toEqual(prior);
  expect(await page.locator(postSelector(head.id,'replies')).isVisible()).toBe(true);
  expect(await page.locator(postSelector(reply.id,'replies')).isVisible()).toBe(true);
  expect(await page.locator(postSelector(head.id)).count()).toBe(0);
},phone));

test.each(['cached','listed but uncached'])('offline reload only reopens the display snapshot (%s)',kind=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject(dm,'Offline cached conversation');
  await openChannel(page,server,dm);await waitForPost(page,post.id);await worker(page);
  const prior=await entry(page);
  await page.context().setOffline(true);server.disconnect();await dom(page,'#app[data-phase=offline]');
  if(kind!=='cached') await page.evaluate(key=>{
    // A second tab saved its own channel; the requested DM is still listed, but its posts are absent.
    const display=JSON.parse(localStorage.getItem(key));
    localStorage.setItem(key,JSON.stringify({...display,channel:'demo',roots:[],replies:[],thread:undefined}));
  },cache);
  await page.reload();await dom(page,'#app[data-phase=offline]');
  expect(await page.locator('#connection-banner:not([hidden])').textContent()).toContain("You're offline");
  if(kind==='cached') {
    expect(await pane(page)).toBe('channel');expect(await entry(page)).toEqual(prior);
    expect(await page.locator(postSelector(post.id)).isVisible()).toBe(true);
  } else {
    expect(await pane(page)).toBe('home');await root(page);
    expect((await entry(page)).run).not.toBe(prior.run);
    expect(await page.locator(postSelector(post.id)).count()).toBe(0);
  }
},{...phone,serviceWorkers:'allow'}));

test.each(['unknown','no longer listed','journal rollback'])('reload falls back to a new Home run: %s',kind=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject(dm,'A conversation that should not reopen');
  await openChannel(page,server,dm);await waitForPost(page,post.id);
  const prior=await entry(page);
  if(kind==='unknown') await page.evaluate(()=>history.replaceState({...history.state,view:{pane:'channel',channel:'unknown'}},''));
  if(kind==='no longer listed') {
    const call=server.fake.call;
    // Leave the outgoing socket alone; install the filter when the reload opens its socket.
    await page.routeWebSocket('**/ws',route=>{
      server.fake.call=(method,params)=>{
        const result=call(method,params);
        return method==='channel.list'?{...result,channels:result.channels.filter(row=>row.id!==dm)}:result;
      };
      route.connectToServer();
    });
  }
  if(kind==='journal rollback') await page.addInitScript(key=>{
    // An outgoing refresh can overwrite the snapshot; advance it only at reload startup.
    if(performance.getEntriesByType('navigation')[0]?.type!=='reload') return;
    const snapshot=JSON.parse(localStorage.getItem(key));
    localStorage.setItem(key,JSON.stringify({...snapshot,seq:snapshot.seq+1000}));
  },cache);
  if(kind!=='unknown') {
    // Force a late list write in the outgoing document before reloading.
    const late=server.fake.inject('demo','Late project update before reload');
    await page.waitForFunction(([key,id])=>JSON.parse(localStorage.getItem(key))?.channels.some(
      row=>row.id==='demo'&&row.last_post===id),[cache,late.id]);
  }
  await reloadLive(page);expect(await pane(page)).toBe('home');await root(page);
  const home=await entry(page);expect(home.run).not.toBe(prior.run);
  await page.goForward();await root(page);
  expect(await pane(page)).toBe('home');expect((await entry(page)).run).toBe(home.run);
},phone));

for(const [direction,label,options] of [
  ['Back','narrow fine-pointer', {viewport:phone.viewport}], ['Forward','phone',phone],
  ['Back','desktop',desktop], ['Forward','desktop',desktop],
]) {
  test(`${direction} from a reloaded ${label} chat rejects a retained slot for a renamed channel`,()=>withChat(browser,async(page,server)=>{
    server.fake.addChannel('beta','channel',['owner','beta/lead']);
    const renamed=server.fake.inject('beta','A project to be renamed');
    const active=server.fake.inject('demo','The project that stays listed');
    const back=direction==='Back';
    await openChannel(page,server,back?'beta':'demo');
    await waitForPost(page,(back?renamed:active).id);
    const first=await entry(page);
    await page.evaluate(channel=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:`c=${channel}`}})),back?'demo':'beta');
    await waitForPost(page,(back?active:renamed).id);
    const second=await entry(page), old=back?first:second, current=back?second:first;
    expect(old.view.channel).toBe('beta');
    expect(current.view.channel).toBe('demo');
    if(!back) {
      // Set up a Forward slot without letting phone Back fold to Home.
      if(options.hasTouch) await page.setViewportSize(desktop.viewport);
      await page.goBack();
      if(options.hasTouch) await page.setViewportSize(phone.viewport);
    }
    await page.waitForFunction(current=>history.state?.id===current.id,current);
    server.fake.addChannel('beta-new','channel',['owner','beta/lead']);removeBeta(server);
    await reloadLive(page);expect(await entry(page)).toEqual(current);
    await (back?page.goBack():page.goForward());
    await page.waitForFunction(old=>history.state?.depth===0||history.state?.id===old.id&&history.state?.view?.channel!=='beta',old);
    expect(await pane(page)).toBe('home');
    const home=await entry(page);expect(home.run).not.toBe(current.run);
    await page.goForward();await root(page);
    expect(await pane(page)).toBe('home');expect((await entry(page)).run).toBe(home.run);
  },options));
}

test.each(['listed','removed'])('Back waits for the first live list before judging an uncached retained slot (%s)',kind=>withChat(browser,async(page,server)=>{
  server.fake.addChannel('beta','channel',['owner','beta/lead']);
  const beta=server.fake.inject('beta','A previously visited project');
  const demo=server.fake.inject('demo','The open project');
  await openChannel(page,server,'beta');await waitForPost(page,beta.id);
  const prior=await entry(page);
  await page.evaluate(()=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:'c=demo'}})));
  await waitForPost(page,demo.id);
  const current=await entry(page);
  await page.evaluate(key=>localStorage.removeItem(key),cache);
  if(kind==='removed') removeBeta(server);
  const {list,release}=await holdFirstList(page);
  try {
    await page.reload();await list;
    await page.goBack();
    expect(await entry(page)).toEqual(prior);
    expect(await page.locator(postSelector(demo.id)).isVisible()).toBe(false);
  } finally {release();}
  await live(page);
  if(kind==='listed') {expect(await entry(page)).toEqual(prior);await waitForPost(page,beta.id);}
  else {await root(page);expect(await pane(page)).toBe('home');expect((await entry(page)).run).not.toBe(current.run);}
},desktop));

async function holdFirstList(page) {
  const list=Promise.withResolvers(), release=Promise.withResolvers(), reads=[];let held=false;
  await page.routeWebSocket('**/ws',route=>{
    const link=route.connectToServer();
    route.onMessage(raw=>{
      const request=JSON.parse(String(raw));
      if(request.method==='channel.history') reads.push(request.params);
      if(!held&&request.method==='channel.list') {
        held=true;list.resolve();void release.promise.then(()=>link.send(raw));
      } else link.send(raw);
    });
  });
  return {list:list.promise,release:release.resolve,reads};
}
async function visitBeta(page,server) {
  server.fake.addChannel('beta','channel',['owner','beta/lead']);
  const beta=server.fake.inject('beta','Old project row'), demo=server.fake.inject('demo','Current project row');
  await openChannel(page,server,'beta');await waitForPost(page,beta.id);
  return {beta,demo};
}
async function visitDemo(page,demo) {
  await page.evaluate(()=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:'c=demo'}})));
  await waitForPost(page,demo.id);
}
function removeBeta(server) {
  const call=server.fake.call;
  server.fake.call=(method,params)=>{
    const result=call(method,params);
    return method==='channel.list'?{...result,channels:result.channels.filter(c=>c.id!=='beta')}:result;
  };
}

test('Back to retained Details of a removed project starts a new Home run',()=>withChat(browser,async(page,server)=>{
  const {demo}=await visitBeta(page,server);
  await page.locator('#open-details').click();await dom(page,'#app[data-pane=details]');
  const details=await entry(page);expect(details.view).toMatchObject({pane:'details',channel:'beta'});
  await visitDemo(page,demo);removeBeta(server);await reloadLive(page);
  await page.goBack();
  expect(await pane(page)).toBe('home');await root(page);expect((await entry(page)).run).not.toBe(details.run);
},desktop));

test('cached rows stay hidden on Back until the first list confirms the project',()=>withChat(browser,async(page,server)=>{
  const {beta,demo}=await visitBeta(page,server), prior=await entry(page);
  await visitDemo(page,demo);
  // A second tab saved beta while the first tab kept its own history stack.
  const other=await page.context().newPage();await openChannel(other,server,'beta');await waitForPost(other,beta.id);
  await other.waitForFunction(([key,id])=>JSON.parse(localStorage.getItem(key))?.roots.some(r=>r.id===id),[cache,beta.id]);
  await other.close();removeBeta(server);
  const {list,release,reads}=await holdFirstList(page);
  try {
    await page.reload();await list;await page.goBack();expect(await entry(page)).toEqual(prior);
    expect(await page.locator('#posts article').count()).toBe(0);expect(reads).toEqual([]);
  } finally {release();}
  await live(page);await root(page);expect(await pane(page)).toBe('home');expect((await entry(page)).run).not.toBe(prior.run);
},desktop));

test('offline Back to a listed project without cached history starts a new Home run',()=>withChat(browser,async(page,server)=>{
  const {demo}=await visitBeta(page,server), prior=await entry(page);
  await visitDemo(page,demo);await worker(page);
  await page.waitForFunction(key=>JSON.parse(localStorage.getItem(key))?.channel==='demo',cache);
  await page.context().setOffline(true);server.disconnect();await dom(page,'#app[data-phase=offline]');
  await page.reload();await dom(page,'#app[data-phase=offline][data-pane=channel]');await waitForPost(page,demo.id);
  await page.goBack();expect(await pane(page)).toBe('home');await root(page);expect((await entry(page)).run).not.toBe(prior.run);
},{...desktop,serviceWorkers:'allow'}));

test('reloaded Details waits for the first list before showing its cached project',()=>withChat(browser,async(page,server)=>{
  const {beta}=await visitBeta(page,server);
  await page.locator('#open-details').click();await dom(page,'#app[data-pane=details]');const prior=await entry(page);
  const {list,release,reads}=await holdFirstList(page);
  try {
    await page.reload();await list;expect(await entry(page)).toEqual(prior);
    expect(await page.locator('#posts article').count()).toBe(0);expect(await pane(page)).not.toBe('details');
    expect(reads).toEqual([]);
  } finally {release();}
  await live(page);expect(await pane(page)).toBe('details');expect(await entry(page)).toEqual(prior);
  await page.goBack();await waitForPost(page,beta.id);
},desktop));

test('an offline reload shows the rendered edit to a detached root',()=>withChat(browser,async(page,server)=>{
  const head=server.fake.inject(dm,'Original offline root',{author:'owner'});
  for(let i=0;i<55;i++) server.fake.inject(dm,`Newer row ${i+1}`);
  const reply=server.fake.inject(dm,'Reply to offline root',{thread:head.id});
  // Do not let a new read mark independently rewrite the display after the edit.
  expect(server.fake.call('channel.seen',{channel:dm,through:reply.id}).error).toBeUndefined();
  await page.goto(`${server.origin}/#${new URLSearchParams({c:dm,t:head.id})}`);
  await waitForPost(page,reply.id,'replies');await live(page);await worker(page);
  expect(await page.locator(postSelector(head.id)).count()).toBe(0);
  const body='A canonical edit rendered before going offline', row=postSelector(head.id,'replies')+' .body';
  expect(server.fake.call('channel.edit',{post:head.id,body}).error).toBeUndefined();
  await page.waitForFunction(([selector,body])=>document.querySelector(selector)?.textContent===body,[row,body]);
  await page.context().setOffline(true);server.disconnect();await dom(page,'#app[data-phase=offline]');
  await page.reload();await dom(page,'#app[data-phase=offline][data-pane=thread]');
  expect(await page.locator(row).textContent()).toBe(body);
  expect(await page.locator(postSelector(head.id)).count()).toBe(0);
},{...phone,serviceWorkers:'allow'}));

test('reload rejects a slot whose Home is outside the retained browser history',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject(dm,'A conversation with a pruned Back path');
  await openChannel(page,server,dm);await waitForPost(page,post.id);
  const prior=await entry(page);
  // Synthetic: imitate pruning the earlier browser slots without relying on an engine-specific limit.
  await page.evaluate(()=>{const depth=history.length+1;history.replaceState({...history.state,depth,id:depth},'');});
  await reloadLive(page);expect(await pane(page)).toBe('home');await root(page);
  expect((await entry(page)).run).not.toBe(prior.run);
},phone));

test('identity denial clears the display and prevents Forward to an old chat run',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject(dm,'A cached DM before denial');
  await openChannel(page,server,dm);await waitForPost(page,post.id);
  const prior=await entry(page);
  server.control.health='identity';server.control.refusal='identity';server.disconnect();
  await dom(page,'#app[data-phase=identity][data-pane=home]');await root(page);
  const home=await entry(page);expect(home.run).not.toBe(prior.run);
  expect(await page.evaluate(key=>localStorage.getItem(key),cache)).toBeNull();
  await page.goForward();await root(page);
  expect(await pane(page)).toBe('home');expect((await entry(page)).run).toBe(home.run);
},phone));
