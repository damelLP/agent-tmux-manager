import {afterAll,beforeAll,expect,it} from 'vitest';
import {dom,launch,withChat} from './message-rig.mjs';
import {touchDrag} from './touch.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});afterAll(async()=>browser?.close());
const id='demo/chief+owner',stage='demo/lead+demo/worker',button=(p,name)=>p.getByRole('button',{name,exact:true});
const row=(p,key)=>p.locator(`#channels [data-channel="${key}"]`),focus=b=>b.evaluate(el=>el===document.activeElement);
const fold=p=>p.locator('details').filter({has:p.locator('summary',{hasText:'Archived'})});
function settings(server,archived=[]) {
  let current={revision:0,archived};const edits=[];
  server.control.http=(req,res)=>{
    if(req.url==='/settings/sections') {res.writeHead(200).end(JSON.stringify({revision:0,sections:[{id:'00000000-0000-4000-8000-000000000001',name:'Filed',channels:[id]}]}));return true;}
    if(req.url!=='/settings/archive') return false;
    const send=status=>res.writeHead(status,{'content-type':'application/json'}).end(JSON.stringify(current));
    if(req.method==='GET') send(200);else {let data='';req.on('data',s=>data+=s);req.on('end',()=>{
      const next=JSON.parse(data);edits.push(next);if(next.revision!==current.revision) return send(409);current={...next,revision:next.revision+1};send(200);
    });}return true;
  };return edits;
}
it('a held filed conversation archives without opening; scrolling cancels, Undo restores focus and unread',()=>withChat(browser,async(page,server)=>{
  const edits=settings(server);await page.goto(server.origin);await dom(page,'[data-user-section]');
  const r=row(page,id);await r.scrollIntoViewIfNeeded();const rect=await r.boundingBox(),x=rect.x+16,y=rect.y+rect.height/2;
  const cdp=await page.context().newCDPSession(page);await page.clock.install();
  await touchDrag(cdp,x,y,0,-25,{cancel:true,beforeEnd:()=>page.clock.runFor(500)});
  expect(await page.locator('dialog[open]').count()).toBe(0);
  await r.scrollIntoViewIfNeeded();const at=await r.boundingBox(),unread=await r.locator('.badge').textContent();
  await cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[{x:at.x+16,y:at.y+at.height/2,id:1}]});await page.clock.runFor(500);
  await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});
  const archive=button(page.getByRole('dialog',{name:'Conversation actions'}),'Archive');expect(await archive.count()).toBe(1);await archive.tap();
  const undo=button(page,'Undo');await undo.waitFor();expect(await page.locator('#app').getAttribute('data-pane')).toBe('home');
  expect(await fold(page).locator('summary .badge').allTextContents()).toEqual(['1 unread']);expect(await r.isVisible()).toBe(false);
  await undo.tap();await dom(page,`[data-user-section] [data-channel="${id}"]`);expect(await focus(r)).toBe(true);expect(await r.locator('.badge').textContent()).toBe(unread);
  expect(edits.map(e=>e.archived)).toEqual([[id],[]]);expect(server.frames.filter(f=>/^channel\.(post|seen|edit|remove)/.test(f.method??''))).toEqual([]);
},{viewport:{width:412,height:915},hasTouch:true}));

it('keyboard actions, open drafts, read-only search and explicit restore',()=>withChat(browser,async(page,server)=>{
  settings(server,[stage,'missing']);await page.goto(server.origin);await dom(page,'[data-user-section]');
  const r=row(page,id),more=button(page,'Actions for demo chief');expect(await more.count()).toBe(1);
  await more.press('Enter');await page.keyboard.press('Escape');expect(await focus(more)).toBe(true);
  await r.click();const draft=page.locator('#channel-form textarea');await draft.fill('keep my draft');
  await r.press('Shift+F10');await button(page.getByRole('dialog'),'Archive').press('Enter');await button(page,'Undo').waitFor();
  expect(await draft.inputValue()).toBe('keep my draft');expect(await page.locator('#channel-title').textContent()).toContain('demo chief');
  await page.locator('#channel-title').locator('..').getByRole('button',{name:/Restore/}).click();await r.waitFor();
  await page.locator('#open-picker').click();expect(await page.locator(`#picker [data-channel="${stage}"]`).count()).toBe(0);
  await page.locator('#picker-search').fill('demo/lead+demo/worker');await page.getByRole('option',{name:/Archived · Read only/}).click();
  expect(await draft.isVisible()).toBe(false);await fold(page).locator('summary').click();
  await button(fold(page),'Restore Unavailable conversation').click();await button(fold(page),'Restore Unavailable conversation').waitFor({state:'detached'});
  const restore=button(fold(page),'Restore demo lead and demo worker');await restore.click();await restore.waitFor({state:'detached'});
  expect(await row(page,stage).locator('xpath=ancestor::details/summary').textContent()).toContain('Behind the scenes');
},{viewport:{width:1897,height:1100}}));

async function holdSeenList(page) {
  const held=Promise.withResolvers();let paused=false;
  await page.routeWebSocket('**/ws',client=>{
    const upstream=client.connectToServer();
    upstream.onMessage(raw=>{
      const {result}=JSON.parse(String(raw));
      if(!paused&&result?.channels?.some(c=>c.id===id&&c.unread===0)) {
        paused=true;held.resolve(()=>client.send(raw));return;
      }
      client.send(raw);
    });
  });
  return held;
}

for(const width of [412,1897]) {
  it('keeps the focused row across a seen refresh before Shift+F10 at '+width,()=>withChat(browser,async(page,server)=>{
    settings(server);const held=await holdSeenList(page);
    for(let n=0;n<36;n++) {
      const peer=`demo/other-${n}`;server.fake.addChannel(peer+'+owner','direct',[peer,'owner']);
      server.fake.inject(peer+'+owner','Another conversation',{author:peer});
    }
    await page.goto(server.origin);const r=row(page,id);
    await dom(page,`[data-user-section] .archive-line [data-channel="${id}"] .badge`);
    await r.click();await page.locator('#channel-form textarea').fill('keep my draft');
    const release=await held.promise;
    if(width===412) {await page.locator('#home-back').click();await dom(page,'#app[data-pane="home"]');}
    await r.focus();const old=await r.elementHandle();expect(await focus(r)).toBe(true);
    const side=page.locator('#side-log'),scroll=await side.evaluate(el=>new Promise(done=>{
      el.addEventListener('scroll',()=>{
        // The bookmark pass can undo an unwanted focus scroll before scrollTop is sampled.
        el.addEventListener('scroll',()=>{el.dataset.scrolledAgain='true';},{once:true});done(el.scrollTop);
      },{once:true});
      el.scrollTop=el.scrollHeight;
    }));
    const notices=page.locator('[role="status"],[aria-live]'),before=await notices.allTextContents();
    expect(scroll).toBeGreaterThan(0);
    release();await page.waitForFunction(el=>!el.isConnected,old);
    expect(await focus(r)).toBe(true);expect(await side.evaluate(el=>el.scrollTop)).toBe(scroll);
    await page.evaluate(()=>new Promise(done=>requestAnimationFrame(done))); // Deliver any queued scroll event.
    expect(await side.getAttribute('data-scrolled-again')).toBeNull();expect(await notices.allTextContents()).toEqual(before);
    await page.keyboard.press('Shift+F10');expect(await focus(button(page.getByRole('dialog'),'Archive'))).toBe(true);
  },{viewport:{width,height:width===412?915:1100}}));
}

it.each(['before','during'])('does not take focus back from the composer when focus moves %s the patch',when=>withChat(browser,async(page,server)=>{
  settings(server);const held=await holdSeenList(page),r=row(page,id),draft=page.locator('#channel-form textarea');
  await page.goto(server.origin);await dom(page,`[data-user-section] .archive-line [data-channel="${id}"] .badge`);
  await r.click();const release=await held.promise,old=await r.elementHandle();
  await r.focus();expect(await focus(r)).toBe(true);
  if(when==='before') await draft.fill('still editing');
  else await r.evaluate(el=>el.addEventListener('blur',()=>document.querySelector('#channel-form textarea').focus(),{once:true}));
  release();await page.waitForFunction(el=>!el.isConnected,old);expect(await focus(draft)).toBe(true);
},{viewport:{width:1897,height:1100}}));

it('leaves focus alone when a late Archive layout moves the focused row inside the closed disclosure',()=>withChat(browser,async(page,server)=>{
  settings(server,[id]);const held=Promise.withResolvers();
  await page.route('**/settings/archive',route=>held.resolve(()=>route.continue()));
  await page.goto(server.origin);const release=await held.promise,r=row(page,id);
  await dom(page,`[data-user-section] [data-channel="${id}"]`);await r.focus();
  const old=await r.elementHandle();expect(await focus(r)).toBe(true);
  await release();await page.waitForFunction(el=>!el.isConnected,old);
  expect(await r.evaluate(el=>el.closest('details')?.open)).toBe(false);
  expect(await page.evaluate(()=>document.activeElement===document.body)).toBe(true);
}));

it('keeps keyboard Archive open when a late seen refresh replaces the row',()=>withChat(browser,async(page,server)=>{
  const edits=settings(server),held=await holdSeenList(page);
  await page.goto(server.origin);const r=row(page,id);
  await dom(page,`[data-user-section] .archive-line [data-channel="${id}"] .badge`);
  await r.click();
  const release=await held.promise; // Hold the real post-seen channel.list response, not a DOM edit.
  const sheet=page.getByRole('dialog',{name:'Conversation actions'}), action=button(sheet,'Archive');
  await r.press('Shift+F10');
  expect(await r.locator('.badge').textContent()).toBe('1');
  expect(await focus(action)).toBe(true);
  const oldRow=await r.elementHandle(), oldButton=await action.elementHandle();
  release();
  await page.waitForFunction(el=>!el.isConnected,oldRow);
  expect(await r.locator('.badge').count()).toBe(0);
  expect(await oldButton.evaluate(el=>el.isConnected),'Archive button must survive the seen-driven row replacement').toBe(true);
  expect(await r.evaluate(el=>el.classList.contains('sheet-origin'))).toBe(true);
  expect(await focus(action)).toBe(true);
  await page.keyboard.press('Enter');await button(page,'Undo').waitFor();
  expect(edits).toEqual([{revision:0,archived:[id]}]);
},{viewport:{width:1897,height:1100}}));

for(const width of [412,1897]) {
  const viewport={width,height:width===412?915:1100};
  it.each(['sections','archive','archived row'])('dismisses the old sheet after a late %s layout at '+width,mode=>withChat(browser,async(page,server)=>{
    settings(server);const sections=mode==='sections',archived=mode==='archived row',held=Promise.withResolvers();
    await page.route('**/settings/'+(sections?'sections':'archive'),route=>held.resolve(()=>archived?
      route.fulfill({json:{revision:1,archived:[id]}}):route.continue()));
    await page.goto(server.origin);const release=await held.promise,r=row(page,id),sheet=page.locator('#section-editor[open]');
    await dom(page,(sections?'#channels .archive-line':'[data-user-section]')+` [data-channel="${id}"]`);
    const old=await r.elementHandle();await r.press('Shift+F10');
    const initial=button(sheet,sections?'Archive':'No section');expect(await focus(initial)).toBe(true);
    await release();await page.waitForFunction(el=>!el.isConnected,old);
    expect(await sheet.count()).toBe(0);expect(await page.locator('.sheet-origin').count()).toBe(0);
    expect(await focus(archived?button(page,'+ New section'):r)).toBe(true);
    if(archived) {await fold(page).locator('summary').click();expect(await button(fold(page),'Restore demo chief').count()).toBe(1);}
    else {await r.press('Shift+F10');expect(await focus(button(sheet,'Archive'))).toBe(true);expect(await button(sheet,'No section').isEnabled()).toBe(true);}
  },{viewport}));

  it('dismisses when the same replacement has different Move choices at '+width,()=>withChat(browser,async(page,server)=>{
    settings(server);const call=server.fake.call;let changed=false;
    server.fake.call=(method,params)=>{const result=call(method,params);
      if(changed&&method==='channel.list') result.channels=result.channels.filter(c=>c.id!==id);
      return result;};
    const chat='demo/lead+owner';await page.goto(server.origin);await dom(page,'[data-user-section] .archive-line');
    const r=row(page,chat),old=await r.elementHandle(),sheet=page.locator('#section-editor[open]');await r.press('Shift+F10');
    expect(await button(sheet,'Filed · 1').isEnabled()).toBe(true);
    changed=true;server.fake.inject(chat,'Incoming while Filed loses a row',{author:'demo/lead',woke:['owner']});
    await page.waitForFunction(el=>!el.isConnected,old);
    expect(await sheet.count()).toBe(0);expect(await focus(r)).toBe(true);
    await r.press('Shift+F10');expect(await button(sheet,'Filed · 0').isEnabled()).toBe(true);
  },{viewport}));

  it('dismisses Archive for a replacement inside a collapsed disclosure at '+width,()=>withChat(browser,async(page,server)=>{
    const edits=settings(server),call=server.fake.call;let refresh=false;
    server.fake.call=(method,params)=>{const result=call(method,params);
      if(refresh&&method==='channel.list') result.channels=result.channels.map(c=>c.id===stage?{...c,unread:c.unread+1}:c);
      return result;};
    await page.goto(server.origin);await dom(page,`#channels .archive-line [data-channel="${stage}"]`);
    const r=row(page,stage),group=r.locator('xpath=ancestor::details');await group.locator('summary').click();
    await r.press('Shift+F10');const sheet=page.locator('#section-editor[open]'),old=await r.elementHandle();
    expect(await focus(button(sheet,'Archive'))).toBe(true);
    // The modal prevents clicking the disclosure. Fold it before a real list refresh replaces the row.
    await group.evaluate(d=>d.open=false);refresh=true;server.fake.inject(stage,'Refresh the folded row');
    await page.waitForFunction(el=>!el.isConnected,old);expect(await r.evaluate(el=>el.checkVisibility())).toBe(false);
    expect(await sheet.count()).toBe(0);expect(await focus(button(page,'+ New section'))).toBe(true);
    await page.keyboard.press('Enter');expect(await sheet.getByRole('textbox',{name:'Section name'}).count()).toBe(1);
    expect(edits).toEqual([]);
  },{viewport}));
}

it.each(['lost receipt','conflict'])('keyboard archive restores focus after %s confirms removal',mode=>withChat(browser,async(page,server)=>{
  settings(server);let snapshot={revision:0,archived:[]};const methods=[];
  const held=Promise.withResolvers(),release=Promise.withResolvers();
  await page.route('**/settings/archive',async route=>{
    const method=route.request().method();methods.push(method);
    if(method==='PUT') {
      held.resolve();await release.promise;snapshot={...route.request().postDataJSON(),revision:1};
      return mode==='conflict'?route.fulfill({status:409,json:snapshot}):route.abort();
    }
    return route.fulfill({json:snapshot});
  });
  await page.goto(server.origin);await dom(page,'[data-user-section] .archive-line');
  const active=page.locator('#channels [data-section-row]:visible');
  const keys=await active.evaluateAll(nodes=>nodes.map(node=>node.dataset.channel));expect(keys.length).toBeGreaterThan(1);
  // Exercise a successor for a lost receipt, and the last row -> Archived for a 409.
  const last=mode==='conflict',key=last?keys.at(-1):keys[0],target=row(page,key);
  const after=last?fold(page).locator('summary'):row(page,keys[1]);
  await target.press('Shift+F10');await button(page.getByRole('dialog'),'Archive').press('Enter');await held.promise;
  try {expect(await target.isVisible()).toBe(true);} finally {release.resolve();}
  await target.waitFor({state:'hidden'});expect(await focus(after)).toBe(true);
  expect(methods).toEqual(mode==='conflict'?['GET','PUT']:['GET','PUT','GET']);expect(await button(page,'Undo').count()).toBe(0);
},{viewport:{width:1897,height:1100}}));

it.each(['channel','thread'])('header Restore keeps focus in the open %s on phone',pane=>withChat(browser,async(page,server)=>{
  const edits=settings(server,[id]),root=server.fake.inject(id,'Archived conversation');
  const params=new URLSearchParams({c:id,...(pane==='thread'&&{t:root.id})});
  await page.goto(`${server.origin}/#${params}`);
  const title=page.locator(`#${pane}-title`),restore=button(title.locator('..'),'Restore demo chief');
  await restore.press('Enter');await restore.waitFor({state:'hidden'});
  expect(await page.locator('#app').getAttribute('data-pane')).toBe(pane);
  expect(await title.isVisible()).toBe(true);expect(await focus(title)).toBe(true);expect(edits).toEqual([{revision:0,archived:[]}]);
},{viewport:{width:412,height:915}}));

it('failed header Restore is explained in the open chat after reconciliation',()=>withChat(browser,async(page,server)=>{
  settings(server,[id]);const methods=[];
  await page.route('**/settings/archive',route=>{
    const method=route.request().method();methods.push(method);
    return route.fulfill(method==='PUT'?{status:503}:{json:{revision:0,archived:[id]}});
  });
  await page.goto(`${server.origin}/#${new URLSearchParams({c:id})}`);
  const restore=button(page.locator('#channel-title').locator('..'),'Restore demo chief');
  await restore.press('Enter');await dom(page,'#section-note:not(:empty)');await page.waitForFunction(()=>!document.querySelector('#channel-title + button').disabled);
  expect(methods).toEqual(['GET','PUT','GET']);expect(await restore.isVisible()).toBe(true);
  expect(await page.getByText('Could not confirm the save. Check the layout before trying again.',{exact:true}).filter({visible:true}).count()).toBe(1);
},{viewport:{width:412,height:915}}));

it.each([412,1897])('keeps archived Down-seat recovery and cold/warm thread routes at %i px',width=>withChat(browser,async(page,server)=>{
  const edits=settings(server,[id]),root=server.fake.inject(id,'Down-seat root',{author:'demo/chief'});
  server.fake.inject(id,'Thread reply',{thread:root.id});
  await page.addInitScript(id=>localStorage.setItem('atm-chat-outbox-1',JSON.stringify([[id,'parked','Recover this draft',null,null,null,null,true]])),id);
  const notice=new URLSearchParams({c:id,t:root.id}).toString();await page.goto(`${server.origin}/#${notice}`);
  await dom(page,'#app[data-pane="thread"]');const restore=page.locator('#thread-title').locator('..').getByRole('button',{name:/Restore/});await restore.waitFor();
  const text=page.locator('#thread-form textarea');await text.fill('Draft stays in thread');
  await page.evaluate(value=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:value}})),notice);
  expect(await text.inputValue()).toBe('Draft stays in thread');
  await page.evaluate(()=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:'c=unavailable'}})));
  await dom(page,'#app[data-pane="home"]');const recovery=page.locator('#side-log details').filter({hasText:'1 message not sent'});await recovery.locator('summary').click();
  expect(await recovery.locator('.outbox .body').textContent()).toBe('Recover this draft');
  await page.evaluate(value=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:value}})),notice);
  await dom(page,'#app[data-pane="thread"]');expect(await text.inputValue()).toBe('Draft stays in thread');expect(await restore.isVisible()).toBe(true);
  expect(edits).toHaveLength(0);
},{viewport:{width,height:915}}));
