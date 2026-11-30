import {afterAll,beforeAll,expect,test} from 'vitest';
import {dom,frame,launch,openChannel,waitForPost,withChat} from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const room='demo', filed='demo/chief+owner', archived='demo/lead+owner';
const screen=width=>({viewport:{width,height:915}});
const rail=(page,id)=>page.locator(`#channels button[data-channel="${id}"]`);
const draft=page=>page.locator('#channel-form textarea');
const focused=el=>el.evaluate(node=>node===document.activeElement);
const at=(page,id)=>page.waitForFunction(id=>history.state?.view?.pane==='channel'&&history.state.view.channel===id,id);

async function setRail(page) {
  await page.route('**/settings/sections',r=>r.fulfill({json:{revision:1,
    sections:[{id:'00000000-0000-4000-8000-000000000001',name:'Filed',channels:[filed]}]}}));
  await page.route('**/settings/archive',r=>r.fulfill({json:{revision:1,archived:[archived]}}));
}

async function roomResult(page) {
  await page.keyboard.press('Control+k');
  const search=page.locator('#picker-search');
  // Wait for the directory response that repaints the picker before acting on a result.
  await search.fill('learning/subject-tutor');
  await page.getByRole('option',{name:/learning\/subject-tutor.*Message person/i}).waitFor();
  await search.fill('#demo');
  return page.locator(`#picker-results [data-channel="${room}"]`);
}

for(const [width,where,id,key] of [
  [1280,'Chats',room,'click'],[1024,'section',filed,'Enter'],[800,'Archive',archived,'click'],
]) test(`reactivating the current ${where} row returns typing to the same draft at ${width}`,()=>withChat(browser,async(page,server)=>{
  await setRail(page);await page.goto(server.origin);await dom(page,'#app[data-phase="live"][data-pane="home"]');
  const row=rail(page,id);
  if(where==='Archive') {await dom(page,`#archived-rows [data-channel="${id}"]`);await page.locator('#archived summary').click();}
  if(where==='section') await dom(page,`[data-user-section] [data-channel="${id}"]`);
  await row.click();await at(page,id);
  const entry=await page.evaluate(()=>history.state.id);
  const input=draft(page);await input.fill('abc');await input.press('Home');await input.press('Shift+ArrowRight');
  if(key==='click') await row.click();else await row.press(key);
  expect(await page.evaluate(()=>history.state.id)).toBe(entry);
  expect(await input.evaluate(el=>[el===document.activeElement,el.value,el.selectionStart,el.selectionEnd])).toEqual([true,'abc',0,1]);
  await page.keyboard.type('x');expect(await input.inputValue()).toBe('xbc');
},screen(width)));

test.each(['click','Enter'])('K1 %s on an already open chat moves focus from the heading to its composer',key=>withChat(browser,async(page,server)=>{
  server.fake.directory();await openChannel(page,server);
  await page.locator('#channel-title').focus();
  const result=await roomResult(page);
  if(key==='click') await result.click();else await page.locator('#picker-search').press('Enter');
  await page.locator('#picker').waitFor({state:'hidden'});
  expect(await focused(draft(page))).toBe(true);
},screen(800)));

test.each([['same row',room,1280],['another row',filed,1024],['channel notification',room,800]])(
  'opening from Details via %s focuses the composer; Back restores the Details button', (source,id,width)=>withChat(browser,async(page,server)=>{
    await openChannel(page,server);
    const details=page.locator('#open-details');
    await details.click();await dom(page,'#app[data-pane="details"]');
    await page.keyboard.press('Escape');await at(page,room);expect(await focused(details)).toBe(true);
    await details.click();await dom(page,'#app[data-pane="details"]');
    if(source==='channel notification') await page.evaluate(id=>navigator.serviceWorker.dispatchEvent(
      new MessageEvent('message',{data:{notice:`c=${encodeURIComponent(id)}`}})),id);
    else await rail(page,id).click();
    await at(page,id);
    expect(await focused(draft(page))).toBe(true);
  },screen(width)));

test('a refresh replacing the just-clicked section row keeps typing in the composer',()=>withChat(browser,async(page,server)=>{
  await setRail(page);
  const held=Promise.withResolvers();let pause=false;
  await page.routeWebSocket('**/ws',client=>{
    const upstream=client.connectToServer();
    upstream.onMessage(raw=>{
      const {result}=JSON.parse(String(raw));
      if(pause&&result?.channels?.some(c=>c.id===filed&&c.unread===2)) {
        pause=false;held.resolve(()=>client.send(raw));return;
      }
      client.send(raw);
    });
  });
  await page.goto(server.origin);await dom(page,`[data-user-section] [data-channel="${filed}"] .badge`);
  const row=rail(page,filed);pause=true;
  const post=server.fake.inject(filed,'Replace the filed row',{author:'demo/chief',woke:['owner']});
  const release=await held.promise;
  await row.click();await at(page,filed);
  const previous=await row.elementHandle();
  expect(await focused(draft(page))).toBe(true);
  release();await page.waitForFunction(node=>!node.isConnected,previous);await waitForPost(page,post.id);
  expect(await focused(draft(page))).toBe(true);
},screen(1024)));

test.each(['rail','picker'])('a trusted touch on a fine-primary %s never focuses the composer',source=>withChat(browser,async(page,server)=>{
  if(source==='picker') server.fake.directory();
  await page.goto(server.origin);await dom(page,'#app[data-phase="live"]');
  const media=()=>page.evaluate(()=>matchMedia('(pointer:fine)').matches);
  expect(await media()).toBe(true);
  const target=source==='picker'?await roomResult(page):rail(page,room);
  await target.waitFor();
  const {x,y,width,height}=await target.boundingBox();
  await page.evaluate(()=>{
    window.activation=[];window.composerFocused=false;
    document.addEventListener('click',e=>window.activation.push([e.pointerType,e.isTrusted]),{capture:true,once:true});
    document.addEventListener('focusin',e=>{if(e.target.matches('#channel-form textarea')) window.composerFocused=true;});
  });
  const cdp=await page.context().newCDPSession(page);
  // Send real touch events without changing Chromium's primary pointer media query.
  await cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[{id:1,x:x+width/2,y:y+height/2}]});
  await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});
  await at(page,room);await frame(page);
  expect(await media()).toBe(true);
  expect(await page.evaluate(()=>[window.activation,window.composerFocused])).toEqual([[['touch',true]],false]);
},screen(1024)));

test('a trusted touch queued during a history rewind never focuses the composer',()=>withChat(browser,async(page,server)=>{
  await page.addInitScript(()=>{
    const go=History.prototype.go;
    // Hold one native traversal, not the app's pending input or navigation state.
    History.prototype.go=function(delta){
      if(window.holdRewind&&delta<0) {window.holdRewind=false;window.releaseRewind=()=>go.call(this,delta);return;}
      return go.call(this,delta);
    };
  });
  await openChannel(page,server);
  const entry=await page.evaluate(()=>history.state.id);
  await page.evaluate(()=>{
    window.holdRewind=true;
    navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{notice:'c=missing'}}));
  });
  await dom(page,'#app[data-phase="live"][data-pane="home"]');
  expect(await page.evaluate(()=>[history.state.id,typeof window.releaseRewind])).toEqual([entry,'function']);
  const target=rail(page,filed);
  await target.scrollIntoViewIfNeeded();
  const {x,y,width,height}=await target.boundingBox();
  await page.evaluate(()=>{
    window.queuedClick=[];window.composeFocus=false;
    document.addEventListener('click',e=>window.queuedClick.push([e.pointerType,e.isTrusted]),{capture:true,once:true});
    document.addEventListener('focusin',e=>{if(e.target.matches('#channel-form textarea')) window.composeFocus=true;});
  });
  const cdp=await page.context().newCDPSession(page);
  await cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[{id:1,x:x+width/2,y:y+height/2}]});
  await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});
  expect(await page.locator('#app').getAttribute('data-pane')).toBe('home');
  expect(await page.evaluate(()=>[matchMedia('(pointer:fine)').matches,window.queuedClick,window.composeFocus])).toEqual([true,[['touch',true]],false]);
  await page.evaluate(()=>window.releaseRewind());await at(page,filed);
  expect(await page.evaluate(()=>[matchMedia('(pointer:fine)').matches,window.composeFocus])).toEqual([true,false]);
},screen(1024)));

test('keyboard activation on a coarse-primary device does not open the software keyboard',()=>withChat(browser,async(page,server)=>{
  await page.goto(server.origin);await dom(page,'#app[data-phase="live"]');
  expect(await page.evaluate(()=>matchMedia('(pointer:coarse)').matches)).toBe(true);
  await rail(page,room).press('Enter');await at(page,room);
  expect(await focused(draft(page))).toBe(false);
},{viewport:{width:412,height:915},hasTouch:true,isMobile:true}));
