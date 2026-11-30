import { afterAll, beforeAll, expect, test } from 'vitest';
import { frame, launch, openChannel, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const card=(page,title)=>page.getByRole('button',{name:title,exact:true});
const dashboard=(page)=>page.locator('#details-tabs').getByRole('button',{name:'Dashboard'});
const reader=(page)=>page.locator('.dashboard-page');
const iframe=(page)=>reader(page).locator('iframe');
const bar=(page,name)=>card(reader(page),name);
const refresh=(page)=>card(page,'Refresh dashboard');
const entry=(id,title)=>({id,title,by:'demo/build-5',updated_at:1,preview:[{label:'Tests green',tone:'done',percent:100}]});
const reply=(res,pages)=>res.writeHead(200,{'Content-Type':'application/json','Cache-Control':'no-store'}).end(JSON.stringify({pages}));
const catalog='/dashboard/catalog?channel=demo', path='/dashboard/pages/build5--test?channel=demo';
const title='Test <summary>', chart='Fixture chart';
const desktop={viewport:{width:1280,height:800}}, phone={viewport:{width:390,height:844},isMobile:true,hasTouch:true};
const reads=(server,url)=>server.http.filter(r=>r.url===url).length;
const position=page=>page.evaluate(()=>({depth:history.state.depth,index:navigation.currentEntry.index,length:history.length}));
const active=locator=>locator.evaluate(el=>el===document.activeElement);
const composer=page=>page.locator('#channel-form textarea');
const currentChat=page=>page.locator('#app[data-pane=channel]');
const listSlot=page=>page.waitForFunction(()=>history.state?.view.detail?.tab==='dashboard'&&!history.state.view.detail.page&&!document.querySelector('dialog.dashboard-page[open]'));
async function enter(page) {
  const launcher=page.locator('#open-details');
  expect(await launcher.getAttribute('aria-controls')).toBe('details');
  await launcher.click();await dashboard(page).click();
}
function fixture(server,pages=[entry('build5--test',title),entry('build5--other','Other chart')]) {
  server.control.http=(req,res)=>{
    const page=pages.find(p=>req.url===`/dashboard/pages/${p.id}?channel=demo`);
    if(req.url===catalog) reply(res,pages);
    else if(page) res.writeHead(200,{'Content-Type':'text/html; charset=utf-8','Cache-Control':'no-store'}).end(`<p>${req.url===path?chart:page.title}</p>`);
    else return false;
    return true;
  };
}
async function show(page,server) {
  fixture(server);await openChannel(page,server);await enter(page);
  const board=card(page,title);await board.waitFor();const original=await position(page);
  await board.click();await iframe(page).contentFrame().getByText(chart).waitFor();
  return {board,original};
}
async function waitFit(page,width,height,left=0) {
  await page.waitForFunction(({width,height,left})=>{
    const dialog=document.querySelector('dialog.dashboard-page'), frame=dialog?.querySelector('iframe');
    if(!frame) return false;
    const d=dialog.getBoundingClientRect(), f=frame.getBoundingClientRect();
    return d.x===left&&d.y===0&&d.width===width-left&&d.height===height&&
      f.x===left+Number(left>0)&&f.width===width-f.x&&f.bottom===height;
  },{width,height,left});
}

// The fake exercises client scope/lifecycle only; the real smoke checks policy.
test('dashboard_cards_are_passive_and_back_restores_list',()=>withChat(browser,async(page,server)=>{
  fixture(server);await openChannel(page,server);await enter(page);
  const board=card(page,title);await board.waitFor();await card(page,'Other chart').waitFor();
  const before=await position(page);
  expect(await iframe(page).count()).toBe(0);expect(reads(server,path)).toBe(0);
  await board.click();const node=iframe(page);
  await node.contentFrame().getByText(chart).waitFor();
  expect(await node.getAttribute('sandbox')).toBe('');
  expect(await node.getAttribute('referrerpolicy')).toBe('no-referrer');
  expect(await node.getAttribute('allow')).toBeNull();
  expect(await node.evaluate(el=>el.contentDocument===null)).toBe(true);
  expect(await position(page)).toEqual({depth:before.depth+1,index:before.index+1,length:before.length+1});
  await bar(page,'Back to Dashboard').evaluate(b=>{b.click();b.click();});
  await listSlot(page);await board.waitFor();
  expect(await active(board)).toBe(true);
  expect(await position(page)).toEqual({...before,length:before.length+1});
  expect(reads(server,catalog)).toBe(1);expect(reads(server,path)).toBe(1);
},desktop));

test('dashboard_refresh_is_bounded_and_scoped',()=>withChat(browser,async(page,server)=>{
  const first=Promise.withResolvers(), refreshRequest=Promise.withResolvers();
  let requests=0;
  server.control.http=(req,res)=>{
    if(req.url!==catalog) return false;
    if(++requests===1) first.resolve(res);
    else if(requests===2) refreshRequest.resolve(res);
    else reply(res,[]);
    return true;
  };
  const empty=page.getByText('No pages published yet.',{exact:true}), board=card(page,'Before refresh');
  await openChannel(page,server);await enter(page);
  const initial=await first.promise;
  expect(await page.getByText('Checking for pages…').isVisible()).toBe(true);
  expect(await empty.isVisible()).toBe(false);expect(await refresh(page).isDisabled()).toBe(true);
  reply(initial,[entry('build5--test','Before refresh')]);await board.waitFor();
  await refresh(page).click();const pending=await refreshRequest.promise;
  expect(await refresh(page).isDisabled()).toBe(true);
  expect(await board.isVisible()).toBe(true);expect(await page.getByText('Refreshing…').isVisible()).toBe(true);
  expect(await empty.isVisible()).toBe(false);expect(reads(server,path)).toBe(0);
  await page.locator('#details-tabs').getByRole('button',{name:'Members'}).click();
  if(!pending.destroyed) reply(pending,[entry('build5--test','Stale title')]);
  await dashboard(page).click();await empty.waitFor();
  expect(requests).toBe(3);
  expect(await card(page,'Stale title').count()).toBe(0);
  expect(await iframe(page).count()).toBe(0);
},desktop));

test('a failed Dashboard refresh retains known cards and is not an empty result',()=>withChat(browser,async(page,server)=>{
  let requests=0;
  server.control.http=(req,res)=>{
    if(req.url!==catalog) return false;
    if(++requests===2) res.writeHead(503).end();else reply(res,[entry('build5--test',title)]);
    return true;
  };
  await openChannel(page,server);await enter(page);const board=card(page,title);await board.waitFor();
  await refresh(page).click();const failure=page.getByText('Dashboard unavailable.');await failure.waitFor();
  expect(await board.isVisible()).toBe(true);expect(await page.getByText('No pages published yet.').isVisible()).toBe(false);
  await refresh(page).click();await failure.waitFor({state:'hidden'});await board.waitFor();
  expect(reads(server,path)).toBe(0);
},desktop));

test.each([{width:1280,height:800,left:512},{width:1920,height:1080,left:768}])(
  'Dashboard beside chat fits at $width px and resizes without navigating',({width,height,left})=>withChat(browser,async(page,server)=>{
    const {board,original}=await show(page,server), opened=await position(page);
    const chat=page.locator('#app>.channel');
    expect((await chat.boundingBox()).width).toBe(left);
    expect(await page.locator('#details').isVisible()).toBe(false);
    await waitFit(page,width,height,left);
    const node=await iframe(page).elementHandle();
    await page.setViewportSize({width:844,height:390});await waitFit(page,844,390);
    await page.setViewportSize({width,height});await waitFit(page,width,height,left);
    expect(await iframe(page).evaluate((el,node)=>el===node,node)).toBe(true);
    expect(await position(page)).toEqual(opened);expect(reads(server,path)).toBe(1);
    await bar(page,'Back to Dashboard').press('Escape');await listSlot(page);await board.waitFor();
    expect(await position(page)).toEqual({...original,length:opened.length});expect(await active(board)).toBe(true);
  },{viewport:{width,height}}));

test('Dashboard fullscreen exits by button, Escape or browser API without consuming Back',()=>withChat(browser,async(page,server)=>{
  const {board,original}=await show(page,server), opened=await position(page);
  const full=bar(page,'Full screen'), leave=bar(page,'Exit full screen');
  const node=await iframe(page).elementHandle();
  for(const exit of [()=>leave.click(),()=>leave.press('Escape'),()=>page.evaluate(()=>document.exitFullscreen())]) {
    await full.click();await leave.waitFor();
    expect(await reader(page).evaluate(d=>d.contains(document.fullscreenElement))).toBe(true);
    await waitFit(page,1280,800);expect(await bar(page,'Back to Dashboard').isVisible()).toBe(true);
    await exit();await full.waitFor();await waitFit(page,1280,800,512);
    expect(await page.evaluate(()=>document.fullscreenElement)).toBeNull();
    expect(await position(page)).toEqual(opened);expect(await iframe(page).evaluate((el,node)=>el===node,node)).toBe(true);
  }
  await page.goBack();await listSlot(page);await board.waitFor();
  expect(await position(page)).toEqual({...original,length:opened.length});expect(await active(board)).toBe(true);
  expect(reads(server,path)).toBe(1);
},desktop));

test('Dashboard reader has no fullscreen button when the API is absent',()=>withChat(browser,async(page,server)=>{
  await page.addInitScript(()=>Object.defineProperty(Element.prototype,'requestFullscreen',{value:undefined}));
  const {board}=await show(page,server);
  expect(await bar(page,'Full screen').isVisible()).toBe(false);
  await bar(page,'Back to Dashboard').click();await board.waitFor();
},desktop));

test('phone Dashboard is edge to edge and Back restores the card before the chat and Home',()=>withChat(browser,async(page,server)=>{
  const {board,original}=await show(page,server), opened=await position(page);
  expect(await page.evaluate(()=>matchMedia('(pointer:coarse)').matches)).toBe(true);
  for(const [width,height] of [[390,844],[844,390]]) {
    await page.setViewportSize({width,height});await waitFit(page,width,height);
    const full=bar(page,'Full screen'), leave=bar(page,'Exit full screen');
    await full.tap();await leave.waitFor();await waitFit(page,width,height);
    expect(await bar(page,'Back to Dashboard').isVisible()).toBe(true);
    await leave.tap();await full.waitFor();
    expect(await position(page)).toEqual(opened);
  }
  await page.goBack();await listSlot(page);await board.waitFor();
  expect(await position(page)).toEqual({...original,length:opened.length});expect(await active(board)).toBe(true);
  await page.goBack();await page.locator('#app[data-pane=channel]').waitFor();
  await page.goBack();await page.locator('#app[data-pane=home]').waitFor();
  expect((await position(page)).depth).toBe(0);
},phone));

test('Dashboard Reload refetches only the current frame and adds no Back entry',()=>withChat(browser,async(page,server)=>{
  const {board,original}=await show(page,server), opened=await position(page);
  const read=Promise.withResolvers(), handle=server.control.http;
  server.control.http=(req,res)=>{
    if(req.url!==path) return handle(req,res);
    read.resolve(res);return true;
  };
  const old=await iframe(page).elementHandle();await bar(page,'Reload').click();
  const res=await read.promise;
  const loading=reader(page).getByText('Loading page…');await loading.waitFor();
  res.writeHead(200,{'Content-Type':'text/html','Cache-Control':'no-store'}).end('<p>Updated fixture chart</p>');
  await iframe(page).contentFrame().getByText('Updated fixture chart').waitFor();await loading.waitFor({state:'hidden'});
  expect(await iframe(page).evaluate((el,node)=>el===node,old)).toBe(true);
  expect(await position(page)).toEqual(opened);expect(reads(server,path)).toBe(2);expect(reads(server,catalog)).toBe(1);
  await page.goBack();await listSlot(page);await board.waitFor();
  expect(await position(page)).toEqual({...original,length:opened.length});expect(await active(board)).toBe(true);
},desktop));

test('reloading the app discards the Dashboard reader without reviving it on Forward',()=>withChat(browser,async(page,server)=>{
  const {board,original}=await show(page,server), opened=await position(page);
  await page.reload({waitUntil:'domcontentloaded'});await listSlot(page);await board.waitFor();
  expect(await position(page)).toEqual({...original,length:opened.length});expect(reads(server,path)).toBe(1);
  await page.evaluate(()=>{
    window.dashboardPops=[];
    addEventListener('popstate',e=>window.dashboardPops.push(e.state?.depth));
  });
  await page.goForward();
  await page.waitForFunction(()=>window.dashboardPops.length>=2);
  expect(await page.evaluate(()=>window.dashboardPops)).toEqual([opened.depth,original.depth]);
  expect(await position(page)).toEqual({...original,length:opened.length});expect(reads(server,path)).toBe(1);
  await page.goBack();await page.locator('#app[data-pane=channel]').waitFor();
  expect((await position(page)).depth).toBe(original.depth-1);
},phone));

test('desktop Dashboard lets chat compose, attach, send and react without replacing its frame',()=>withChat(browser,async(page,server)=>{
  const {original}=await show(page,server), opened=await position(page), d=reader(page);
  expect(await d.evaluate(el=>el.matches(':modal'))).toBe(false);
  const node=await iframe(page).elementHandle(), field=composer(page), send=page.locator('#channel-form button[type=submit]');
  const message='Sent while reading the Dashboard';
  const log=page.locator('#channel-log');await log.hover();
  const top=await log.evaluate(el=>el.scrollTop);expect(top).toBeGreaterThan(0);
  await page.mouse.wheel(0,-350);await page.waitForFunction(top=>document.querySelector('#channel-log').scrollTop<top,top);
  await field.fill(message);
  await send.focus();await page.keyboard.press('Tab');expect(await active(bar(page,'Back to Dashboard'))).toBe(true);
  await page.keyboard.press('Shift+Tab');expect(await active(send)).toBe(true);
  const file='/fixture/dashboard-note.txt';
  await page.route('**/upload?*',route=>route.fulfill({status:201,json:{path:file,size:4}}));
  await page.locator('#channel-form .attach-plus').click();
  const chosen=page.waitForEvent('filechooser');await card(page,'Files').click();
  await (await chosen).setFiles({name:'dashboard-note.txt',mimeType:'text/plain',buffer:Buffer.from('note')});
  await card(page,'Remove dashboard-note.txt').waitFor();await send.click();
  const row=page.locator('#posts article[data-post-id]').filter({hasText:message});await row.waitFor();
  expect(server.frames.filter(f=>f.method==='channel.post').map(f=>f.params)).toEqual([
    expect.objectContaining({channel:'demo',body:message,attachments:[file]})]);
  await card(row,'Message actions').press('Enter');
  await page.getByRole('group',{name:'Choose reaction'}).getByRole('button',{name:'Thumbs up'}).click();
  await row.getByRole('button',{name:/Thumbs up/}).waitFor();
  expect(await position(page)).toEqual(opened);expect(opened.depth).toBe(original.depth+1);
  expect(await iframe(page).evaluate((el,node)=>el===node,node)).toBe(true);expect(reads(server,path)).toBe(1);
},desktop));

test('desktop Dashboard Escape only closes from the reader bar',()=>withChat(browser,async(page,server)=>{
  const {board,original}=await show(page,server), opened=await position(page);
  expect(await reader(page).evaluate(el=>el.matches(':modal'))).toBe(false);
  const field=composer(page);await field.fill('Unsent while reading');await field.press('Escape');
  expect(await active(field)).toBe(true);expect(await position(page)).toEqual(opened);expect(await iframe(page).count()).toBe(1);
  await bar(page,'Back to Dashboard').press('Escape');await listSlot(page);
  expect(await field.inputValue()).toBe('Unsent while reading');expect(await active(board)).toBe(true);
  expect(await position(page)).toEqual({...original,length:opened.length});
  await board.click();await iframe(page).contentFrame().getByText(chart).waitFor();
  await page.locator('#open-details').click();await listSlot(page);
  expect(await active(board)).toBe(true);expect(await position(page)).toEqual({...original,length:opened.length});
},desktop));

test('replying in a thread from the desktop split leaves one Back to the chat',()=>withChat(browser,async(page,server)=>{
  const root=server.fake.inject('demo','Thread while Dashboard is open');
  server.fake.inject('demo','First fixture reply',{thread:root.id});
  const {original}=await show(page,server), opened=await position(page);
  expect(await reader(page).evaluate(el=>el.matches(':modal'))).toBe(false);
  await page.locator(`#posts article[data-post-id="${root.id}"]`).getByRole('button',{name:/1 reply/}).click();
  await page.locator('#app[data-pane=thread]').waitFor();expect(await iframe(page).count()).toBe(0);
  expect(await position(page)).toEqual(opened);
  await page.goBack();await currentChat(page).waitFor();expect((await position(page)).depth).toBe(original.depth-1);
  expect(await iframe(page).count()).toBe(0);
  await page.goForward();await page.locator('#app[data-pane=thread]').waitFor();expect(await position(page)).toEqual(opened);
  expect(await iframe(page).count()).toBe(0);expect(reads(server,path)).toBe(1);
},desktop));

test('switching chat from the desktop split replaces the reader slot',()=>withChat(browser,async(page,server)=>{
  const {original}=await show(page,server), opened=await position(page);
  expect(await reader(page).evaluate(el=>el.matches(':modal'))).toBe(false);
  await composer(page).press('Control+k');
  const picker=page.locator('#picker');const search=picker.getByRole('combobox');
  await search.fill('demo/chief');await picker.getByRole('option',{name:/demo\/chief.*Open DM/}).click();
  await currentChat(page).waitFor();expect(await page.evaluate(()=>history.state.view.channel)).toBe('demo/chief+owner');
  expect(await position(page)).toEqual(opened);expect(await iframe(page).count()).toBe(0);
  await page.goBack();await page.waitForFunction(()=>history.state.view.pane==='channel'&&history.state.view.channel==='demo');
  expect((await position(page)).depth).toBe(original.depth-1);expect(await iframe(page).count()).toBe(0);
  expect(reads(server,path)).toBe(1);
},desktop));

test('resizing a desktop Dashboard draft switches modality without moving its frame or caret',()=>withChat(browser,async(page,server)=>{
  await show(page,server);const opened=await position(page), d=reader(page), field=composer(page);
  expect(await d.evaluate(el=>el.matches(':modal'))).toBe(false);
  const node=await iframe(page).elementHandle();
  await field.fill('Draft through resize');
  await field.evaluate(el=>el.setSelectionRange(2,7));
  await page.setViewportSize({width:844,height:390});await waitFit(page,844,390);
  await page.locator('.dashboard-page:modal').waitFor();
  expect(await active(bar(page,'Back to Dashboard'))).toBe(true);
  await page.setViewportSize({width:1280,height:800});await waitFit(page,1280,800,512);
  await page.locator('.dashboard-page[open]:not(:modal)').waitFor();
  expect(await field.inputValue()).toBe('Draft through resize');
  expect(await field.evaluate(el=>[el.selectionStart,el.selectionEnd])).toEqual([2,7]);
  expect(await active(field)).toBe(true);
  expect(await iframe(page).evaluate((el,node)=>el===node,node)).toBe(true);
  expect(await position(page)).toEqual(opened);expect(reads(server,path)).toBe(1);
},desktop));

const notice=(page,target)=>page.evaluate(notice=>navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice}})),target);

// Check sends in the page rather than racing a receipt against the rig's socket read.
test('native Dashboard fullscreen does not mark the hidden chat seen until exit',()=>withChat(browser,async(page,server)=>{
  await page.addInitScript(()=>{
    const send=WebSocket.prototype.send;
    window.seen=[];
    WebSocket.prototype.send=function(data) {
      const f=JSON.parse(data);
      if(f.method==='channel.seen') window.seen.push(f.params);
      return send.call(this,data);
    };
  });
  await show(page,server);await bar(page,'Full screen').click();await bar(page,'Exit full screen').waitFor();
  const channel='demo', {id:through}=server.fake.inject(channel,'Unread under Dashboard',{author:'demo/lead'});
  await waitForPost(page,through);await frame(page);
  expect(await page.locator('#channel-log').isVisible()).toBe(false);
  expect(await page.evaluate(()=>!!document.fullscreenElement)).toBe(true);
  expect(await page.evaluate(()=>window.seen)).not.toContainEqual({channel,through});
  await bar(page,'Exit full screen').click();await bar(page,'Full screen').waitFor();
  expect(await page.locator('#channel-log').isVisible()).toBe(true);
  await page.waitForFunction(id=>window.seen.some(f=>f.channel==='demo'&&f.through===id),through);
},desktop));

test('a warm same-chat notification returns from the phone Dashboard to the original chat slot',()=>withChat(browser,async(page,server)=>{
  fixture(server);await openChannel(page,server);const chat=await position(page);
  await enter(page);await card(page,title).tap();await iframe(page).contentFrame().getByText(chart).waitFor();
  const opened=await position(page);
  await notice(page,'c=demo');await currentChat(page).waitFor();
  expect(await position(page)).toEqual({...chat,length:opened.length});
  expect(await iframe(page).count()).toBe(0);
  expect(await page.locator('#app>.channel').evaluate(el=>el.contains(document.activeElement))).toBe(true);
  await page.goBack();await page.locator('#app[data-pane=home]').waitFor();expect((await position(page)).depth).toBe(0);
},phone));

test('a warm notification for another chat thread still folds thread to chat to Home on a phone',()=>withChat(browser,async(page,server)=>{
  const channel='demo/chief+owner', root=server.fake.inject(channel,'Elsewhere');
  const reply=server.fake.inject(channel,'Notified',{thread:root.id});
  await show(page,server);await notice(page,`c=${encodeURIComponent(channel)}&t=${root.id}`);
  await waitForPost(page,reply.id,'replies');
  await page.goBack();await currentChat(page).waitFor();expect(await page.evaluate(()=>history.state.view.channel)).toBe(channel);
  await page.goBack();await page.locator('#app[data-pane=home]').waitFor();expect((await position(page)).depth).toBe(0);
  expect(reads(server,path)).toBe(1);
},phone));

async function forwardProbe(page,steps,pops) {
  await page.evaluate(steps=>{
    window.dashboardPopSignal?.abort();
    const controller=window.dashboardPopSignal=new AbortController(), depths=window.dashboardPops=[];
    addEventListener('popstate',e=>depths.push(e.state?.depth),{signal:controller.signal});
    history.go(steps);
  },steps);
  await page.waitForFunction(pops=>window.dashboardPops.length>=pops||!!document.querySelector('.dashboard-page iframe'),pops);
  await frame(page);
  return page.evaluate(()=>window.dashboardPops);
}

test('app reload over a borrowed chat photo retires the photo and Dashboard reader without fetching',()=>withChat(browser,async(page,server)=>{
  const photo=Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAOv/Z/gAAAAASUVORK5CYII=','base64');
  await page.route('**/file?*',route=>route.fulfill({contentType:'image/png',body:route.request().method()==='HEAD'?undefined:photo,
    headers:{'content-length':String(photo.length)}}));
  server.fake.inject('demo','Photo fixture',{attachments:['/fixture/map.png']});
  const {original}=await show(page,server);await card(page,'map.png').click();await page.locator('#photo-view:modal').waitFor();
  const overPhoto=await position(page);
  expect(await page.evaluate(()=>history.state.photo)).toBe(true);expect(overPhoto.index).toBe(original.index+2);
  await page.reload({waitUntil:'domcontentloaded'});
  await page.waitForFunction(depth=>document.querySelector('#app').dataset.phase==='live'&&
    (history.state.depth===depth||!!document.querySelector('.dashboard-page iframe')),original.depth);
  expect(await position(page)).toEqual({...original,length:overPhoto.length});
  expect(await iframe(page).count()).toBe(0);expect(reads(server,path)).toBe(1);
  expect(await forwardProbe(page,2,3)).toEqual([original.depth+1,original.depth+1,original.depth]);
  expect(await forwardProbe(page,1,2)).toEqual([original.depth+1,original.depth]);
  expect(await position(page)).toEqual({...original,length:overPhoto.length});
  expect(await page.locator('#photo-view:modal').count()).toBe(0);
  expect(await iframe(page).count()).toBe(0);expect(reads(server,path)).toBe(1);
},desktop));

test('Forward after app reload on the Dashboard catalogue discards only the old document’s reader',()=>withChat(browser,async(page,server)=>{
  const {board,original}=await show(page,server), opened=await position(page);
  await page.goBack();await listSlot(page);await page.reload({waitUntil:'domcontentloaded'});await board.waitFor();
  expect(await forwardProbe(page,1,2)).toEqual([opened.depth,original.depth]);
  expect(await position(page)).toEqual({...original,length:opened.length});
  expect(await iframe(page).count()).toBe(0);expect(reads(server,path)).toBe(1);
  await board.click();await iframe(page).contentFrame().getByText(chart).waitFor();
  await page.goBack();await listSlot(page);await page.goForward();await iframe(page).contentFrame().getByText(chart).waitFor();
  expect(await position(page)).toEqual(opened);expect(reads(server,path)).toBe(3);
},desktop));

test('a withdrawn Dashboard page returns to the catalogue with focus only after a successful reconnect list',()=>withChat(browser,async(page,server)=>{
  const {original}=await show(page,server), opened=await position(page), defaultHttp=server.control.http;
  const reconnect=async()=>{
    server.control.blocked=true;server.disconnect();
    await page.waitForFunction(()=>document.querySelector('#app').dataset.phase!=='live'&&!document.querySelector('.dashboard-page iframe'));
    server.control.blocked=false;await page.evaluate(()=>dispatchEvent(new Event('online')));
  };
  await reconnect();await iframe(page).contentFrame().getByText(chart).waitFor();
  expect(await position(page)).toEqual(opened);expect(reads(server,path)).toBe(2);
  const next=Promise.withResolvers();
  server.control.http=(req,res)=>{if(req.url!==catalog) return defaultHttp(req,res);next.resolve(res);return true;};
  await reconnect();const pending=await next.promise;
  await page.getByText('Checking for pages…').waitFor();expect(await position(page)).toEqual(opened);
  pending.writeHead(503).end();await page.getByText('Dashboard unavailable.').waitFor();
  expect(await position(page)).toEqual(opened);
  server.control.http=(req,res)=>{
    if(req.url!==catalog) return defaultHttp(req,res);
    reply(res,[entry('build5--other','Other chart')]);return true;
  };
  await refresh(page).click();await card(page,'Other chart').waitFor();await listSlot(page);
  expect(await position(page)).toEqual({...original,length:opened.length});
  expect(await active(refresh(page))).toBe(true);expect(await iframe(page).count()).toBe(0);expect(reads(server,path)).toBe(2);
  await page.goBack();await currentChat(page).waitFor();expect((await position(page)).depth).toBe(original.depth-1);
},desktop));

test('the bridge’s empty catalogue response retires the last Dashboard reader',()=>withChat(browser,async(page,server)=>{
  const {original}=await show(page,server), opened=await position(page), defaultHttp=server.control.http;
  server.control.http=(req,res)=>{
    if(req.url!==catalog) return defaultHttp(req,res);
    res.writeHead(404).end();return true;
  };
  server.control.blocked=true;server.disconnect();
  await page.waitForFunction(()=>document.querySelector('#app').dataset.phase!=='live');
  server.control.blocked=false;await page.evaluate(()=>dispatchEvent(new Event('online')));
  await page.getByText('No pages published yet.').waitFor();await listSlot(page);
  expect(await position(page)).toEqual({...original,length:opened.length});
  expect(await active(refresh(page))).toBe(true);expect(reads(server,path)).toBe(1);
},desktop));

test('Dashboard restores card focus across repeated opens of a 20-card catalogue with a maximum-byte title',()=>withChat(browser,async(page,server)=>{
  const pages=Array.from({length:20},(_,i)=>entry(`test--p${i}`,i===19?'界'.repeat(32):`Board ${i}`));
  fixture(server,pages);await openChannel(page,server);await enter(page);const before=await position(page);
  await card(page,pages[19].title).waitFor();expect(await page.locator('.dashboard-cards>button').count()).toBe(20);
  const requests=()=>server.http.filter(r=>r.url.startsWith('/dashboard/pages/')).length;
  expect(requests()).toBe(0);
  for(const i of [19,0,19,1,2]) {
    const name=pages[i].title, board=card(page,name);
    await board.click();await iframe(page).contentFrame().getByText(name,{exact:true}).waitFor();
    expect(await reader(page).getAttribute('aria-label')).toBe(name);expect(await iframe(page).getAttribute('title')).toBe(name);
    expect((await position(page)).depth).toBe(before.depth+1);
    await bar(page,'Back to Dashboard').evaluate(b=>{b.click();b.click();});await listSlot(page);
    expect((await position(page)).depth).toBe(before.depth);expect(await active(board)).toBe(true);
  }
  expect(requests()).toBe(5);
},desktop));
