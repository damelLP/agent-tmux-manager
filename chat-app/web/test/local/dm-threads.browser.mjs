import {afterAll,beforeAll,expect,test} from 'vitest';
import {dom,frame,launch,openChannel,postSelector,waitForPost,withChat} from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});

test('a DM-only reply stays unread until a thread notification reveals it at New',()=>withChat(browser,async(page,server)=>{
  const channel='demo/chief+owner',root=server.fake.inject(channel,'Read root');
  server.fake.call('channel.seen',{channel,through:root.id});
  const reply=server.fake.inject(channel,'Unread peer reply',{thread:root.id});
  const summary=()=>server.fake.call('channel.list',{}).channels.find(c=>c.id===channel);
  await page.goto(`${server.origin}/#${new URLSearchParams({c:channel})}`);
  await dom(page,'#app[data-phase=live][data-pane=channel]');await dom(page,`${postSelector(root.id)} .reply-count`);await frame(page);
  expect(summary()).toMatchObject({unread:1,seen_through:root.id});
  expect(await page.locator('#posts .new-line').count()).toBe(0);
  const seen=Promise.withResolvers(),call=server.fake.call;
  server.fake.call=(method,params)=>{const r=call(method,params);
    if(method==='channel.seen'&&params.through===reply.id) seen.resolve();return r;};
  // A fresh app window opened by the service worker receives this channel + root route.
  await page.goto(`${server.origin}/index.html#${new URLSearchParams({c:channel,t:root.id})}`);
  await dom(page,`#replies .new-line + [data-post-id="${reply.id}"]`);await seen.promise;
  expect(summary()).toMatchObject({unread:0,seen_through:reply.id});
}));

test.each([false,true])('a DM reply queued across Watch reconnect appears only in its requested scopes (shared: %s)',shared=>withChat(browser,async(page,server)=>{
  const channel='demo/chief+owner', root=server.fake.inject(channel,'Thread root');
  const peer=server.fake.inject(channel,'Only for this thread',{thread:root.id});
  const resume=Promise.withResolvers(),writes=[];let link=0;
  await page.routeWebSocket('**/ws',client=>{
    const at=++link,up=client.connectToServer();let watch=false;
    up.onClose((code,reason)=>{void client.close({code:code===1006||code===1005?undefined:code,reason});});
    client.onMessage(raw=>{const f=JSON.parse(String(raw));if(f.type==='watch') watch=true;
      if(f.method==='channel.post') writes.push(f.params);up.send(raw);});
    up.onMessage(raw=>{if(at===2&&watch&&JSON.parse(String(raw)).type==='pong') {
      watch=false;resume.resolve(()=>client.send(raw));
    } else client.send(raw);});
  });
  await openChannel(page,server,channel);
  const count=page.locator(postSelector(root.id)).getByRole('button',{name:/^1 reply\b/});
  await count.click();await waitForPost(page,peer.id,'replies');
  expect(await page.locator(postSelector(peer.id)).count()).toBe(0);
  const form=page.locator('#thread-form');if(shared) await form.getByRole('checkbox').check();
  server.disconnect();const release=await resume.promise;
  const body='Owner reply queued during reconnect';await form.locator('textarea').fill(body);await form.locator('button[type=submit]').click();
  expect(writes).toEqual([]);
  expect(await page.locator('#replies .outbox .body').allTextContents()).toEqual([body]);
  expect(await page.locator('#posts .outbox .body').allTextContents()).toEqual(shared?[body]:[]);
  release();await page.locator(postSelector(root.id)).getByRole('button',{name:/^2 replies\b/,includeHidden:true}).waitFor({state:'attached'});
  const ids=server.fake.call('channel.history',{channel,thread:root.id}).posts.map(p=>p.id);
  expect(ids.slice(0,2)).toEqual([root.id,peer.id]);expect(ids).toHaveLength(3);
  await waitForPost(page,ids[2],'replies');if(shared) await waitForPost(page,ids[2]);
  expect(await page.locator('#replies article').evaluateAll(rows=>rows.map(r=>r.dataset.postId))).toEqual(ids);
  expect(await page.locator(postSelector(ids[2])).count()).toBe(Number(shared));
  expect(writes).toEqual([{body,client_key:expect.any(String),reply_to:root.id,...(shared&&{also_in_chat:true})}]);
  expect(await page.evaluate(()=>JSON.parse(localStorage.getItem('atm-chat-outbox-1')??'[]'))).toEqual([]);
}));

test('a cached shared DM reply keeps its place with no thread link when its root is not cached',()=>withChat(browser,async(page,server)=>{
  const channel='demo/chief+owner', root=server.fake.inject(channel,'Older root context'), newer=[];
  for(let i=0;i<31;i++) newer.push(server.fake.inject(channel,`Newer DM post ${i+1}`).id);
  const shared=server.fake.inject(channel,'A reply shared to the DM',{thread:root.id,also_in_chat:true});
  await openChannel(page,server,channel);await waitForPost(page,root.id);
  const row=page.locator(postSelector(shared.id));
  await row.getByRole('button',{name:'Replied in a thread · Older root context',exact:true}).waitFor();
  await page.evaluate(async()=>{
    const sw=navigator.serviceWorker;
    await sw.ready;
    if(!sw.controller) await new Promise(done=>sw.addEventListener('controllerchange',done,{once:true}));
  });
  await page.context().setOffline(true);server.disconnect();
  await dom(page,'#app[data-phase=offline]');await page.reload();
  await dom(page,'#app[data-phase=offline][data-pane=channel]');
  await waitForPost(page,shared.id);
  const ids=await page.locator('#posts article[data-post-id]').evaluateAll(rows=>rows.map(r=>r.dataset.postId));
  expect(ids).toEqual([...newer.slice(-29),shared.id]);
  expect(await row.locator('.quote').allTextContents()).toEqual(['Replied in a thread']);
  expect(await row.getByRole('button',{name:/^Replied in a thread\b/}).count()).toBe(0);
  expect(await row.getByRole('link',{name:/^Replied in a thread\b/}).count()).toBe(0);
},{serviceWorkers:'allow'}));
