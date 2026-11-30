import {afterAll,beforeAll,expect,it} from 'vitest';
import {dom,launch,openChannel,waitForPost,withChat} from './message-rig.mjs';
import {touchDrag} from './touch.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>browser?.close());
const button=(box,name)=>box.getByRole('button',{name,exact:true});
const focused=loc=>loc.evaluate(e=>e===document.activeElement);
const phone={hasTouch:true,viewport:{width:412,height:915}};
async function hold(page,cdp,at) {
  const r=await at.boundingBox(), point={x:r.x+16,y:r.y+r.height/2,id:1};
  await cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[point]});
  await page.clock.runFor(500);
  await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});
}

it('groups message actions on touch and never removes without confirmation',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject('demo','Keep until confirmed',{author:'owner'});
  await openChannel(page,server);const row=await waitForPost(page,post.id),menu=page.getByRole('dialog',{name:'Message actions'});
  const cdp=await page.context().newCDPSession(page);await page.clock.install();await hold(page,cdp,row.locator('.body'));
  const rect=name=>button(menu,name).boundingBox(),[reaction,reply,copy,edit,remove]=await Promise.all(['Eyes','Reply in thread','Copy text','Edit','Remove'].map(rect));
  expect(reply.y).toBe(copy.y);expect(reply.x+reply.width).toBeLessThan(copy.x);expect(reaction.y).toBeLessThan(reply.y);
  expect(edit.y).toBeGreaterThan(reply.y);expect(remove.y).toBeGreaterThan(edit.y);
  expect(await button(menu,'Close').evaluate(e=>getComputedStyle(e).clipPath)).not.toBe('none');
  const swipeAt=await menu.boundingBox();await touchDrag(cdp,206,swipeAt.y+15,0,72);
  expect(await menu.count()).toBe(0);expect(await focused(row)).toBe(true);
  await hold(page,cdp,row.locator('.body'));await page.touchscreen.tap(10,15);
  expect(await menu.count()).toBe(0);expect(await focused(row)).toBe(true);
  await hold(page,cdp,row.locator('.body'));await button(menu,'Remove').tap();
  expect(server.frames.filter(f=>f.method==='channel.remove')).toHaveLength(0);
  await button(page.getByRole('dialog'),'Cancel').tap();expect(await focused(row)).toBe(true);
  await hold(page,cdp,row.locator('.body'));await button(menu,'Remove').tap();await button(page.getByRole('dialog'),'Remove message').tap();
  await dom(page,`[data-post-id="${post.id}"] .body.post-status`);
  expect(server.frames.filter(f=>f.method==='channel.remove').map(f=>f.params)).toEqual([{post:post.id}]);
},phone));

it('Back dismisses the actions before traversing from the channel to Home',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject('demo','Back is dismissal first');await openChannel(page,server);
  const row=await waitForPost(page,post.id);await page.clock.install();await hold(page,await page.context().newCDPSession(page),row.locator('.body'));
  const pane=()=>page.locator('#app').getAttribute('data-pane');
  expect(await page.locator('#message-actions[open]').count()).toBe(1);
  await page.evaluate(()=>history.back());await dom(page,'#message-actions:not([open])');
  expect(await page.locator('dialog[open]').count()).toBe(0);expect(await pane()).toBe('channel');expect(await focused(row)).toBe(true);
  await page.goBack();await dom(page,'#app[data-pane="home"]');
},phone));

it('anchors the section action list beside the keyboard opener and reveals Close only on focus',()=>withChat(browser,async(page,server)=>{
  server.control.http=(req,res)=>{if(req.url!=='/settings/sections')return false;
    res.writeHead(200,{'Content-Type':'application/json'}).end(JSON.stringify({revision:0,sections:[]}));return true;};
  await page.goto(server.origin);const row=page.locator('#channels [data-channel="demo"]');await dom(page,'#channels [data-section-row]');
  await dom(page,'#channels button[data-key="+"]:not(:disabled)');await row.press('Shift+F10');
  const menu=page.getByRole('dialog',{name:'Move to section'}),box=await menu.boundingBox(),anchor=await row.boundingBox();
  expect(Math.abs(box.y-anchor.y)).toBeLessThan(12);expect(box.x).toBeGreaterThanOrEqual(anchor.x+anchor.width);expect(box.width).toBeLessThan(300);
  expect(await button(menu,'Cancel').count()).toBe(0);await page.keyboard.press('Shift+Tab');
  const close=button(menu,'Close');expect(await focused(close)).toBe(true);expect(await close.evaluate(e=>getComputedStyle(e).clipPath)).toBe('none');
  await close.press('Enter');expect(await focused(row)).toBe(true);
  await row.press('Shift+F10');await page.keyboard.press('Escape');expect(await focused(row)).toBe(true);
},{viewport:{width:1897,height:1100}}));

const desk={viewport:{width:1897,height:915}};
async function openMove(page,server) {
  server.control.http=(req,res)=>{if(req.url!=='/settings/sections')return false;
    res.writeHead(200,{'Content-Type':'application/json'}).end('{"revision":0,"sections":[]}');return true;};
  await page.goto(server.origin);await dom(page,'#channels button[data-key="+"]:not(:disabled)');
  const row=page.locator('#channels [data-channel="demo/lead+owner"]');await row.press('Shift+F10');return row;
}
it('keeps Move anchored after an inbound post and returns focus to the live row',()=>withChat(browser,async(page,server)=>{
  const row=await openMove(page,server),old=await row.elementHandle(),sheet=page.locator('#section-editor[open]');
  expect(await sheet.count()).toBe(1);
  server.fake.inject('demo/lead+owner','New while menu open',{author:'demo/lead',woke:['owner']});
  await page.waitForFunction(el=>!el.isConnected,old);
  expect(await sheet.count()).toBe(1);
  expect(await row.evaluate(el=>el.classList.contains('sheet-origin'))).toBe(true);
  await page.keyboard.press('Escape');expect(await focused(row)).toBe(true);
  expect(await row.evaluate(el=>el.classList.contains('sheet-origin'))).toBe(false);
},desk));

it('dismisses Move when the conversation is no longer listed',()=>withChat(browser,async(page,server)=>{
  const key='demo/lead+owner',call=server.fake.call;let missing=false;
  server.fake.call=(method,params)=>{
    const result=call(method,params);
    if(missing&&method==='channel.list') result.channels=result.channels.filter(c=>c.id!==key);
    return result;
  };
  const row=await openMove(page,server),sheet=page.locator('#section-editor[open]');expect(await sheet.count()).toBe(1);
  missing=true;server.fake.inject(key,'Refresh the conversation list');
  await row.waitFor({state:'detached'});expect(await sheet.count()).toBe(0);
  expect(await focused(button(page,'+ New section'))).toBe(true);
},desk));

it('centres both desktop sheets with a dim backdrop without CSS anchors',()=>withChat(browser,async(page,server)=>{
  const post=server.fake.inject('demo','Legacy CSS');
  // Make the browser discard anchor declarations and evaluate feature queries as unsupported.
  await page.route('**/*.css',async route=>{const response=await route.fetch();const css=(await response.text())
    .replaceAll('anchor-name','not-a-css-property').replaceAll('anchor(','unsupported-anchor(');
    await route.fulfill({response,body:css});});
  await openMove(page,server);
  async function centered(){const menu=page.getByRole('dialog'),r=await menu.boundingBox();
    expect.soft(Math.abs(r.x*2+r.width-1897)).toBeLessThan(2);expect.soft(Math.abs(r.y*2+r.height-915)).toBeLessThan(2);
    expect.soft(await menu.evaluate(d=>getComputedStyle(d,'::backdrop').backgroundColor)).toBe('rgba(17, 17, 17, 0.6)');}
  await centered();await page.keyboard.press('Escape');await page.locator('#channels [data-channel="demo"]').click();
  const row=await waitForPost(page,post.id);await row.locator('.message-trigger').press('Enter');await centered();
},desk));

it('keeps a full list of destinations reachable when neither side of the anchor is tall enough',()=>withChat(browser,async(page,server)=>{
  const sections=Array.from({length:16},(_,i)=>({id:`00000000-0000-4000-8000-${String(i).padStart(12,'0')}`,name:`List ${i+1}`,channels:[]}));
  server.control.http=(req,res)=>{if(req.url!=='/settings/sections')return false;
    res.writeHead(200,{'Content-Type':'application/json'}).end(JSON.stringify({revision:0,sections}));return true;};
  await page.goto(server.origin);await page.getByRole('button',{name:'List 16 section options'}).waitFor();
  await page.locator('#channels [data-channel="demo/lead+owner"]').press('Shift+F10');
  const menu=page.getByRole('dialog',{name:'Move to section'}),r=await menu.boundingBox();
  expect(r.y).toBeGreaterThanOrEqual(0);expect(r.y+r.height).toBeLessThanOrEqual(700);
  await button(menu,'List 16 · 0').focus();const last=await button(menu,'List 16 · 0').boundingBox();
  expect(last.y+last.height).toBeLessThanOrEqual(700);
},{viewport:{width:1897,height:700}}));
