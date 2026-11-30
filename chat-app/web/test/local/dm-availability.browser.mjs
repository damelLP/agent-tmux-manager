import { afterAll, beforeAll, expect, test } from 'vitest';
import { dom, launch, openChannel, openThread, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const phone={isMobile:true,hasTouch:true}; // withChat's 412 px viewport
const chiefSeat='demo/chief', chief='demo/chief+owner', lead='demo/lead+owner';
const note=scope=>scope.getByRole('status').filter({hasText:/last reported/i});

function reported(fake, channel, getState) {
  const call=fake.call;
  fake.call=(method,params)=>{
    const result=call(method,params);
    if(method==='channel.list') {
      const row=result.channels.find(c=>c.id===channel), state=getState();
      row.members=row.members.map(m=>m.address==='owner'?m:{address:m.address,...(state!==undefined&&{state})});
    }
    return result;
  };
}
const watchChiefSamples=page=>page.addInitScript(({channel,seat})=>{
  const Socket=window.WebSocket;
  window.WebSocket=class extends Socket {
    constructor(...args) {
      super(...args);
      this.addEventListener('message',event=>{
        const {result}=JSON.parse(event.data);
        const activity=Array.isArray(result)&&result.find(a=>a.agent_id===seat&&a.state==='ready')?.activity;
        const state=result?.channels?.find(c=>c.id===channel)?.members.find(m=>m.address===seat)?.state;
        // The application has consumed the reply and its microtasks before this frame.
        if(activity||state) requestAnimationFrame(()=>{
          if(activity) document.documentElement.dataset.chiefActivity=activity;
          if(state) document.documentElement.dataset.chiefListState=state;
        });
      });
    }
  };
},{channel:chief,seat:chiefSeat});
const onlineFixture=page=>page.addInitScript(()=>{
  Object.defineProperty(navigator,'onLine',{get:()=>!sessionStorage.getItem('fixture-offline')});
});
const setOnline=(page,online)=>page.evaluate(online=>{
  if(online) sessionStorage.removeItem('fixture-offline');else sessionStorage.setItem('fixture-offline','1');
  dispatchEvent(new Event(online?'online':'offline'));
},online);

test('the down note clears on a live ready list; text Send and its queued key survive the change',()=>withChat(browser,async(page,server)=>{
  let state='down';reported(server.fake,chief,()=>state);
  await onlineFixture(page);
  const first=Promise.withResolvers();let held=false;
  await page.routeWebSocket('**/ws',client=>{
    const upstream=client.connectToServer();
    upstream.onMessage(raw=>client.send(raw));
    client.onMessage(raw=>{
      const f=JSON.parse(String(raw));
      if(!held&&f.method==='channel.post') {held=true;first.resolve(f.params);return;}
      upstream.send(raw);
    });
  });
  await openChannel(page,server,chief);
  expect(await note(page.locator('.pane.channel')).allTextContents()).toEqual([expect.stringMatching(/demo chief.*last reported down/i)]);
  const form=page.locator('#channel-form'), send=form.getByRole('button',{name:'Send',exact:true});
  const body='Send this even while the peer is down';
  await form.getByRole('textbox').fill(body);
  expect(await send.isEnabled()).toBe(true);
  await send.tap();
  const params=await first.promise;
  const [channel,key,savedBody]=await page.evaluate(()=>JSON.parse(localStorage.getItem('atm-chat-outbox-1')).at(0));
  expect(key).toBeTruthy();
  expect([channel,savedBody]).toEqual([chief,body]);
  expect(params).toEqual({channel:chief,client_key:key,body});

  state='ready'; // An ordinary watched post triggers the existing channel.list refresh.
  const fence=server.fake.inject(chief,'Live list fence',{author:'demo/chief'});
  await waitForPost(page,fence.id);
  expect(await note(page).count()).toBe(0);
  await setOnline(page,false);await dom(page,'#app[data-phase="offline"]');
  await setOnline(page,true);
  await page.locator('#posts [data-post-id] .body').getByText(body,{exact:true}).waitFor();
  expect(server.frames.filter(f=>f.method==='channel.post').map(f=>f.params)).toEqual([params]);
  const allowed=['channel.history','channel.list','channel.post','channel.seen','decision.list'];
  expect(server.frames.flatMap(f=>f.method&&!allowed.includes(f.method)?[f.method]:[])).toEqual([]);
},phone));

test.each([['working','is working…'],['attention_needed','needs you at the computer']])('sampled %s wins over a stale down list',(activity,copy)=>withChat(browser,async(page,server)=>{
  const {fake}=server;
  reported(fake,chief,()=>'down');
  fake.setActivity('demo/worker','idle'); // Enable the app's existing optional agent.list read.
  const call=fake.call;
  fake.call=(method,params)=>{
    if(method==='agent.list') fake.setActivity(chiefSeat,activity); // No watched event or matching channel.list update.
    return call(method,params);
  };
  await watchChiefSamples(page);
  await openChannel(page,server,chief);
  await dom(page,`html[data-chief-activity="${activity}"]`);
  expect(await page.locator('.pane.channel .activity').textContent()).toBe(`demo chief ${copy}`);
},phone));

test('a peer state-only list refresh keeps keyboard focus on the same Home row',()=>withChat(browser,async(page,server)=>{
  await watchChiefSamples(page);await page.goto(server.origin);
  const link=`#app[data-phase="live"][data-pane="home"] #channels [data-channel="${chief}"]`;
  await dom(page,link);await dom(page,'html[data-chief-list-state="down"]');
  const row=page.locator(link);await row.focus();
  const original=await row.elementHandle();
  expect(await original.evaluate(b=>b===document.activeElement)).toBe(true);
  server.fake.setActivity(chiefSeat,'idle');
  server.fake.inject('demo','Unrelated watched post');
  await dom(page,'html[data-chief-list-state="ready"]');
  expect(await original.evaluate(b=>b.isConnected&&b===document.activeElement)).toBe(true);
}));

test.each([['absent',undefined],['null',null]])('the starting note in an open DM thread clears for %s member state',(_label,next)=>withChat(browser,async(page,server)=>{
  let state='starting';reported(server.fake,lead,()=>state);
  const root=server.fake.inject(lead,'Thread with a starting peer');
  server.fake.inject(lead,'First reply',{thread:root.id});
  await openChannel(page,server,lead);
  await openThread(page,root.id);
  expect(await note(page.locator('.pane.thread')).allTextContents()).toEqual([expect.stringMatching(/demo lead.*last reported starting/i)]);
  state=next;
  const fence=server.fake.inject(lead,'Fresh thread reply',{thread:root.id});
  await waitForPost(page,fence.id,'replies');
  // Thread history can already include the post before the next channel.list updates the member.
  await note(page).waitFor({state:'detached'});
},phone));

test('a down report disappears on disconnect and in an offline reload with a stale member state',()=>withChat(browser,async(page,server)=>{
  await onlineFixture(page);
  const row=server.fake.inject(chief,'Cached conversation',{author:'demo/chief'});
  await openChannel(page,server,chief);
  await waitForPost(page,row.id);
  expect(await note(page).isVisible()).toBe(true);
  await setOnline(page,false);await dom(page,'#app[data-phase="offline"]');
  expect(await note(page).count()).toBe(0);
  await page.evaluate(channel=>{
    const key='atm-chat-display-1', stale=JSON.parse(localStorage.getItem(key));
    stale.channels.find(c=>c.id===channel).members.find(m=>m.address!=='owner').state='down';
    localStorage.setItem(key,JSON.stringify(stale));
  },chief);
  await page.reload();await dom(page,'#app[data-phase="offline"][data-pane="channel"]');
  await waitForPost(page,row.id);
  expect(await page.locator('#channel-form').isVisible()).toBe(true);
  expect(await note(page).count()).toBe(0);
},phone));

test('starting seats in a project and in a read-only pair do not show an owner DM note',()=>withChat(browser,async(page,server)=>{
  await openChannel(page,server,'demo');
  expect(await page.locator('#channel-form').isVisible()).toBe(true);
  expect(await note(page).count()).toBe(0);
  await page.locator('#home-back').tap();
  await dom(page,'#app[data-pane="home"]');
  await page.getByText('Behind the scenes · #demo',{exact:true}).tap();
  await page.locator('#channels [data-channel="demo/lead+demo/worker"]').tap();
  expect(await page.locator('#channel-readonly').isVisible()).toBe(true);
  expect(await page.locator('#channel-form').isVisible()).toBe(false);
  expect(await note(page).count()).toBe(0);
},phone));
