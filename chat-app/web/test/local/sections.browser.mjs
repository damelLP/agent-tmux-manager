import {join} from 'node:path';
import {afterAll,beforeAll,expect,it} from 'vitest';
import {dom,frame,launch,withChat} from './message-rig.mjs';
import {touchDrag} from './touch.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});
const route='/settings/sections', channel='demo/lead+owner';
const row=(page,id=channel)=>page.locator(`#channels [data-channel="${id}"]`);
const add=page=>page.getByRole('button',{name:'+ New section',exact:true});
const control=(box,name)=>box.getByRole('button',{name,exact:true});
const options=(page,name)=>control(page,`${name} section options`);
const dialog=page=>page.locator('#section-editor');
const titles=page=>page.locator('#channels [data-user-section] .sect').allTextContents();
const active=loc=>loc.evaluate(node=>node===document.activeElement);

function store(server,snapshot={revision:0,sections:[]},beforePut) {
  const edits=[];
  server.control.http=(req,res)=>{
    if(req.url!==route) return false;
    const send=status=>res.writeHead(status,{'Content-Type':'application/json','Cache-Control':'no-store'}).end(JSON.stringify(snapshot));
    if(req.method==='GET') send(200);
    else {
      let body='';req.setEncoding('utf8');req.on('data',part=>body+=part);
      req.on('end',async()=>{
        const next=JSON.parse(body);edits.push(next);
        snapshot=(await beforePut?.(next))??snapshot;
        if(next.revision!==snapshot.revision) return send(409);
        snapshot={revision:next.revision+1,sections:next.sections};send(200);
      });
    }
    return true;
  };
  return {edits,value:()=>snapshot};
}
async function open(page,server) {
  await page.goto(server.origin);await dom(page,'#app[data-phase="live"]');
  expect(await dialog(page).count()).toBe(1);
  await add(page).waitFor();
}
async function named(page,name) {
  await dialog(page).getByRole('textbox',{name:'Section name'}).fill(name);
  await control(dialog(page),'Save').click();
  await options(page,name).waitFor();
}

it('puts filed rows above the Chats group and hides its heading without sections',()=>withChat(browser,async(page,server)=>{
  const other='demo/chief+owner';
  store(server,{revision:1,sections:[
    {id:'00000000-0000-4000-8000-000000000001',name:'Learning',channels:[channel]},
    {id:'00000000-0000-4000-8000-000000000002',name:'Builds',channels:[other]},
  ]});
  await page.route('**/settings/archive',route=>route.fulfill({json:{revision:0,archived:[]}}));
  await open(page,server);
  const nav=page.getByRole('navigation',{name:'Conversations'});
  const archived=nav.locator('#archived summary'), chats=nav.getByRole('heading',{name:'Chats',exact:true});
  await row(page).waitFor();await row(page,other).waitFor();await archived.waitFor();
  if(process.env.ATM_CHAT_TEST_SHOTS) {
    await frame(page);
    await page.screenshot({path:join(process.env.ATM_CHAT_TEST_SHOTS,'sections-on-top.png')});
  }
  const top=locator=>locator.evaluate(node=>node.getBoundingClientRect().top);
  const positions=await Promise.all([row(page),row(page,other),row(page,'demo'),add(page),
    nav.getByText('Behind the scenes · #demo',{exact:true}),archived].map(top));
  expect.soft(positions).toEqual(positions.toSorted((a,b)=>a-b));
  expect.soft(await chats.isVisible()).toBe(true);
  if(await chats.isVisible()) {
    expect(await top(chats)).toBeGreaterThan(positions[1]);
    expect(await top(chats)).toBeLessThan(positions[2]);
  }
  for(const name of ['Learning','Builds']) {
    await options(page,name).click();await control(dialog(page),'Delete section').click();
    await control(dialog(page),'Delete').click();await options(page,name).waitFor({state:'detached'});
  }
  expect(await nav.locator('h2').count()).toBe(0);
  expect(await top(row(page,'demo'))).toBeLessThan(await top(add(page)));
}));

it.each([
  ['keeps the same chat focused',412,true,false],
  ['keeps the same chat focused',1897,false,false],
  ['does not retarget a removed control',412,true,true],
])('%s when the last section is deleted remotely at %i px',(_,width,archive,removed)=>withChat(browser,async(page,server)=>{
  if(archive) await page.route('**/settings/archive',request=>request.fulfill({json:{revision:0,archived:[]}}));
  const entered=Promise.withResolvers(), release=Promise.withResolvers();
  let deleted=false;
  await page.route(`**${route}`,async request=>{
    if(!deleted) return request.fulfill({json:{revision:0,sections:[{id:'00000000-0000-4000-8000-000000000001',name:'Learning',channels:[]}]}});
    entered.resolve();await release.promise;
    return request.fulfill({json:{revision:1,sections:[]}});
  });
  await open(page,server);
  const section=page.locator('#channels [data-user-section]'), target=removed?section.locator('button[aria-expanded]'):row(page,'demo');
  await target.focus();
  const original=await target.elementHandle();
  await page.context().setOffline(true);await dom(page,'#app[data-phase="offline"]');deleted=true;
  try {
    await page.context().setOffline(false);await entered.promise;
    expect(await original.evaluate(node=>node===document.activeElement)).toBe(true);
  } finally {release.resolve();}
  await section.waitFor({state:'detached'});
  if(!removed) expect(await target.isVisible()).toBe(true);
  expect(await original.evaluate(node=>({connected:node.isConnected,
    focus:node===document.activeElement?'original':document.activeElement.tagName
  }))).toEqual(removed?{connected:false,focus:'BODY'}:{connected:true,focus:'original'});
},{viewport:{width,height:915}}));

it('suspends ring sampling when the last visible peers are folded and resumes on unfold',()=>withChat(browser,async(page,server)=>{
  store(server,{revision:1,sections:[{id:'00000000-0000-4000-8000-000000000001',name:'Learning',channels:[channel,'demo/chief+owner']}]});
  const sample=pct=>server.fake.setContextProjects([{id:'demo',seats:[{agent_id:'demo/lead',state:'ready',context_percentage:pct}]}]);
  const calls=()=>server.frames.filter(f=>f.method==='org.tree').length;
  sample(32);await page.clock.install();await open(page,server);
  await page.getByRole('button',{name:/^demo lead 32% context used/}).waitFor();
  expect(calls()).toBe(1);
  const fold=page.locator('[data-user-section] .sect');await fold.click();
  expect(await fold.getAttribute('aria-expanded')).toBe('false');
  expect(await page.locator('.meter:visible').count()).toBe(0);
  sample(67);await page.clock.fastForward(60_001);await frame(page);
  expect(calls()).toBe(1);
  await fold.click();
  await page.getByRole('button',{name:/^demo lead 67% context used/}).waitFor();
  expect(calls()).toBe(2);
},{viewport:{width:412,height:915}}));

it('files a touch-held owner conversation without selecting it',()=>withChat(browser,async(page,server)=>{
  const saved=store(server);await open(page,server);
  await add(page).tap();await named(page,'<i>Learning</i>');
  expect(await page.locator('#channels .sect i').count()).toBe(0);
  const navigate=page.locator('#app');
  const from=server.frames.length, badge=await row(page).locator('.badge').allTextContents();
  const cdp=await page.context().newCDPSession(page);
  const inside=await row(page).boundingBox();expect(inside).toBeTruthy();
  const x=inside.x+30,y=inside.y+inside.height/2;
  await page.clock.install();
  await touchDrag(cdp,x,y,0,-30,{cancel:true,beforeEnd:()=>page.clock.runFor(500)});
  expect(await dialog(page).isVisible()).toBe(false);
  const start=()=>cdp.send('Input.dispatchTouchEvent',{type:'touchStart',touchPoints:[{x,y,id:1}]});
  const end=()=>cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});
  await start();await page.clock.runFor(500);expect(await dialog(page).isVisible()).toBe(false);
  await end();await dialog(page).waitFor();
  expect(await dialog(page).getAttribute('aria-label')).toBe('Move to section');
  await dialog(page).evaluate(d=>d.requestClose());await dialog(page).waitFor({state:'hidden'});
  expect(await active(row(page))).toBe(true);
  await start();await page.clock.runFor(500);await end();
  await dialog(page).getByRole('button',{name:/^<i>Learning<\/i>/}).tap();
  await page.locator(`[data-user-section] [data-channel="${channel}"]`).waitFor();
  expect(saved.edits).toHaveLength(2);
  expect(saved.value().sections[0].channels).toEqual([channel]);
  expect(await row(page).locator('.meter').count()).toBe(1);
  expect(await row(page).locator('.badge').allTextContents()).toEqual(badge);
  expect(await navigate.getAttribute('data-pane')).toBe('home');
  expect(server.frames.slice(from).filter(f=>/^channel\.(post|seen|edit|remove)/.test(f.method??''))).toEqual([]);
  await row(page).tap();await dom(page,'#app[data-pane="channel"]');
},{hasTouch:true}));

it('supports desktop keyboard, context menus, section order, rename and delete',()=>withChat(browser,async(page,server)=>{
  const saved=store(server);await open(page,server);
  await add(page).click();await named(page,'Learning');
  await add(page).click();await named(page,'Builds');
  await row(page).click({button:'right'});await dialog(page).waitFor();
  expect(await dialog(page).getByRole('button',{name:'No section',exact:false}).isDisabled()).toBe(true);
  await page.keyboard.press('Escape');expect(await active(row(page))).toBe(true);
  await row(page).press('Shift+F10');await dialog(page).waitFor();
  expect(await active(dialog(page).getByRole('button',{name:/^Learning/}))).toBe(true);
  await page.keyboard.press('Enter');
  await page.locator(`[data-user-section] [data-channel="${channel}"]`).waitFor();
  await options(page,'Learning').press('Enter');
  expect(await control(dialog(page),'Move up').isDisabled()).toBe(true);
  await control(dialog(page),'Move down').click();
  await page.waitForFunction(()=>[...document.querySelectorAll('#channels [data-user-section] .sect')].map(el=>el.textContent).join(',')==='Builds,Learning');
  expect(await active(options(page,'Learning'))).toBe(true);
  await options(page,'Learning').click();await control(dialog(page),'Rename section').click();await named(page,'Course');
  expect(await titles(page)).toEqual(['Builds','Course']);
  await options(page,'Course').click();await control(dialog(page),'Delete section').click();
  expect(await dialog(page).getByText(/conversations go back to your main list/i).count()).toBe(1);
  await control(dialog(page),'Delete').click();
  await options(page,'Course').waitFor({state:'detached'});
  expect(await row(page).locator('xpath=ancestor::section[@data-user-section]').count()).toBe(0);
  expect(await titles(page)).toEqual(['Builds']);
  expect(await active(add(page))).toBe(true);
  expect(saved.edits).toHaveLength(6);
  expect(server.http.some(r=>/notify|subscription/.test(r.url)&&r.method!=='GET')).toBe(false);
},{viewport:{width:1897,height:1100}}));

it('leaves an inbound DM unread behind the section editor until dismissal',()=>withChat(browser,async(page,server)=>{
  const dm='demo/chief+owner';
  store(server,{revision:1,sections:[{id:'00000000-0000-4000-8000-000000000001',name:'Learning',channels:[]}]});
  await open(page,server);await row(page,dm).click();
  await dom(page,'#posts [data-post-id]');
  const badge=row(page,dm).locator('.badge');await badge.waitFor({state:'hidden'});
  await options(page,'Learning').click();await control(dialog(page),'Rename section').click();
  const name=dialog(page).getByRole('textbox',{name:'Section name'});await name.waitFor();
  const post=server.fake.inject(dm,'Incoming while editing the layout',{author:'demo/chief',woke:['owner']});
  const seen=()=>server.frames.filter(f=>f.method==='channel.seen'&&f.params.channel===dm&&f.params.through===post.id);
  await dom(page,`#posts [data-post-id="${post.id}"]`);await frame(page);
  expect(await name.isVisible()).toBe(true);
  expect(seen()).toHaveLength(0);
  await badge.waitFor();
  await control(dialog(page),'Cancel').click();await badge.waitFor({state:'hidden'});
  expect(seen()).toHaveLength(1);
},{viewport:{width:1897,height:1100}}));

it('keeps only confirmed sections offline and never queues edits or caches layout',()=>withChat(browser,async(page,server)=>{
  const saved=store(server);await open(page,server);
  await add(page).click();await named(page,'Learning');
  await row(page,'demo').click();await dom(page,'#app[data-pane="channel"]');
  const draft=page.locator('#channel-form textarea');await draft.fill('Retain my draft');
  await options(page,'Learning').click();await control(dialog(page),'Rename section').click();
  await page.context().setOffline(true);await dom(page,'#app[data-phase="offline"]');
  await dialog(page).waitFor({state:'hidden'});
  expect(await options(page,'Learning').isDisabled()).toBe(true);
  expect(await draft.inputValue()).toBe('Retain my draft');
  expect(saved.edits).toHaveLength(1);
  await page.context().setOffline(false);await dom(page,'#app[data-phase="live"]');
  await page.waitForFunction(()=>![...document.querySelectorAll('#channels [data-user-section] button')].at(-1)?.disabled);
  expect(saved.edits).toHaveLength(1);
  expect(await draft.inputValue()).toBe('Retain my draft');
  await page.evaluate(()=>navigator.serviceWorker.ready.then(()=>true));await frame(page);
  const urls=await page.evaluate(async()=> (await Promise.all((await caches.keys()).map(async k=>(await (await caches.open(k)).keys()).map(r=>r.url)))).flat());
  expect(urls.some(url=>url.endsWith('/settings/sections'))).toBe(false);
},{viewport:{width:1897,height:1100},serviceWorkers:'allow'}));

const phone={hasTouch:true,isMobile:true,viewport:{width:412,height:915}};
const chief='demo/chief+owner', archivedId='owner+system';
const group=(n,name,channels=[])=>({id:`00000000-0000-4000-8000-${String(n).padStart(12,'0')}`,name,channels});
const groups=[group(1,'Learning',[channel]),group(2,'Builds',[chief]),group(3,'Other')];
const header=(page,name)=>page.locator('.section-head .sect').filter({hasText:new RegExp(`^${name}$`)});
const inGroup=(page,section)=>page.locator(`[data-user-section="${section.id}"] [data-channel]`);
const order=loc=>loc.evaluateAll(rows=>rows.map(r=>r.dataset.channel));
const lift=page=>page.locator('.rail-lift');
const drops=page=>page.locator('.rail-before,.rail-after,.rail-into');
const noWrites=(page,server,saved,count)=>Promise.all([
  expect.poll(()=>saved.edits.length).toBe(count),
  expect.poll(()=>page.locator('#app').getAttribute('data-pane')).toBe('home'),
  expect.poll(()=>server.frames.filter(f=>/^channel\.(seen|post|edit|remove|react)$/.test(f.method??'')).length).toBe(0),
  expect.poll(()=>server.http.filter(r=>r.url==='/settings/archive'&&r.method==='PUT').length).toBe(0),
]);

async function touchRail(page,server,{archive=[],revision=4,sections=groups,beforePut}={}) {
  const saved=store(server,{revision,sections},beforePut);
  await page.route('**/settings/archive',r=>archive===null?r.fulfill({status:404}):r.fulfill({json:{revision:0,archived:archive}}));
  await open(page,server);await frame(page);
  const time=Date.now();await page.clock.install({time});await page.clock.pauseAt(time+60_000);
  const cdp=await page.context().newCDPSession(page);
  const send=(type,touchPoints=[])=>cdp.send('Input.dispatchTouchEvent',{type,touchPoints});
  let point;
  async function at(target,f=.5) {
    const r=await target.boundingBox();expect(r).toBeTruthy();
    return {x:r.x+Math.min(90,r.width/2),y:r.y+r.height*f,id:1};
  }
  const finger={at,
    async start(target){point=await at(target);await send('touchStart',[point]);},
    async hold(target){await finger.start(target);await page.clock.runFor(500);expect(await lift(page).count()).toBe(1);},
    move:p=>send('touchMove',[p]),
    async aim(target,f){await finger.move(await at(target,f));await page.clock.runFor(16);},
    end:()=>send('touchEnd'),cancel:()=>send('touchCancel'),
    second:()=>send('touchStart',[point,{...point,x:point.x+30,id:2}]),
    async drop(from,to,f){await finger.hold(from);await finger.aim(to,f);expect(await drops(page).count()).toBe(1);await finger.end();},
  };
  return {saved,finger};
}

it('phone lifts at dwell and opens chat and section menus only on release',()=>withChat(browser,async(page,server)=>{
  const {finger,saved}=await touchRail(page,server);
  for (const [source,actions] of [[row(page),['Archive','No section']],[header(page,'Learning'),['Rename section','Delete section','Move down']]]) {
    const p=await finger.at(source);
    await finger.start(source);await finger.move({...p,x:p.x+5});await page.clock.runFor(499);
    expect(await lift(page).count()).toBe(0);expect(await dialog(page).isVisible()).toBe(false);
    await page.clock.runFor(1);
    expect(await dialog(page).isVisible()).toBe(false);
    expect(await lift(page).getAttribute('aria-hidden')).toBe('true');
    await finger.move({...p,x:p.x+11});await finger.end();expect(await dialog(page).isVisible()).toBe(true);
    for(const action of actions) expect(await control(dialog(page),action).count()).toBe(1);
    await page.keyboard.press('Escape');expect(await active(source)).toBe(true);
    expect(await lift(page).count()).toBe(0);
  }
  await noWrites(page,server,saved,0);
  const fold=header(page,'Learning');expect(await fold.getAttribute('aria-expanded')).toBe('true');
  await fold.tap();expect(await fold.getAttribute('aria-expanded')).toBe('false');
  await row(page,chief).tap();await dom(page,'#app[data-pane="channel"]');
},phone));

it('phone swipes before dwell and autoscrolls only after a held drag reaches the rail edge',()=>withChat(browser,async(page,server)=>{
  const sections=[...groups,...Array.from({length:13},(_,i)=>group(i+4,`More ${i+1}`))];
  const {finger,saved}=await touchRail(page,server,{sections});
  const side=page.locator('#side-log'), scroll=()=>side.evaluate(e=>e.scrollTop), box=await side.boundingBox();
  const top=()=>side.evaluate(el=>new Promise(done=>{
    if(!el.scrollTop) return done();
    el.addEventListener('scrollend',()=>done(),{once:true});el.scrollTop=0;
  }));
  await top();
  const source=header(page,'Other'), p=await finger.at(source);
  expect(p.y).toBeGreaterThan(box.y);
  const swipe=await side.evaluateHandle(el=>({ended:new Promise(done=>{
    function end(){
      if(el.scrollTop<=0) return;
      el.removeEventListener('scrollend',end);done();
    }
    el.addEventListener('scrollend',end);
  })}));
  await finger.start(source);await finger.move({...p,y:p.y-45});await finger.move({...p,y:p.y-145});
  await expect.poll(scroll).toBeGreaterThan(0);await finger.cancel();
  await page.clock.runFor(500);expect(await lift(page).count()).toBe(0);expect(await dialog(page).isVisible()).toBe(false);
  // A queued native scroll can overwrite the reset even after touchCancel replies.
  await swipe.evaluate(({ended})=>ended);await swipe.dispose();
  await top();
  const lists=()=>server.frames.filter(f=>f.method==='channel.list').length, before=lists();
  await finger.hold(header(page,'Learning'));
  await finger.aim(row(page,chief));await page.clock.runFor(16);
  expect(await scroll()).toBe(0);expect(await lift(page).count()).toBe(1);
  await finger.end();await page.clock.runFor(32);expect(lists()).toBe(before);
  expect(await page.locator('#app[data-refreshing="side"]').count()).toBe(0);
  await finger.hold(source);
  await finger.move({...p,y:box.y+box.height-3});await page.clock.runFor(32);
  const first=await scroll();expect(first).toBeGreaterThan(0);
  const firstTarget=await drops(page).evaluateAll(nodes=>nodes.map(n=>n.textContent));
  await page.clock.runFor(160);expect(await scroll()).toBeGreaterThan(first);
  expect(await drops(page).evaluateAll(nodes=>nodes.map(n=>n.textContent))).not.toEqual(firstTarget);
  await finger.cancel();
  // CDP can reply before the renderer handles pointercancel.
  await lift(page).waitFor({state:'detached'});
  const canceled=await scroll();await page.clock.runFor(64);
  expect(await scroll()).toBe(canceled);expect(await drops(page).count()).toBe(0);
  await noWrites(page,server,saved,0);
},{...phone,viewport:{width:412,height:580}}));

it('phone files, reorders and unfiles chats with stable placement on reload',()=>withChat(browser,async(page,server)=>{
  const entered=Promise.withResolvers(), release=Promise.withResolvers();
  const sections=[...groups,group(4,'Empty')];
  const {finger,saved}=await touchRail(page,server,{sections,async beforePut(next){if(next.revision===4){entered.resolve();await release.promise;}}});
  const chat=row(page,'demo'), folded=header(page,'Empty');
  await folded.tap();
  try {
    await finger.drop(chat,folded);await entered.promise;
    expect(await order(inGroup(page,sections[3]))).toEqual([]);
    expect(await dialog(page).isVisible()).toBe(false);
  } finally {release.resolve();}
  await expect.poll(()=>order(inGroup(page,sections[3]))).toEqual(['demo']);
  expect(await folded.getAttribute('aria-expanded')).toBe('false');
  await folded.tap();
  await finger.drop(chat,header(page,'Builds'));
  await expect.poll(()=>order(inGroup(page,groups[1]))).toEqual([chief,'demo']);
  await finger.drop(chat,row(page,chief),.2);
  await expect.poll(()=>order(inGroup(page,groups[1]))).toEqual(['demo',chief]);
  await finger.drop(chat,row(page,chief),.8);
  await expect.poll(()=>order(inGroup(page,groups[1]))).toEqual([chief,'demo']);
  await finger.drop(row(page),page.getByRole('heading',{name:'Chats',exact:true}));
  await expect.poll(()=>order(inGroup(page,groups[0]))).toEqual([]);
  expect(saved.edits.map(edit=>[edit.revision,edit.sections.map(s=>s.channels)])).toEqual([
    [4,[[channel],[chief],[],['demo']]], [5,[[channel],[chief,'demo'],[],[]]],
    [6,[[channel],['demo',chief],[],[]]], [7,[[channel],[chief,'demo'],[],[]]], [8,[[],[chief,'demo'],[],[]]],
  ]);
  await noWrites(page,server,saved,5);
  await page.reload();await open(page,server);
  expect(await order(inGroup(page,groups[1]))).toEqual([chief,'demo']);
  expect(await order(page.locator('#channels > section[data-key=""] [data-channel]'))).toContain(channel);
},phone));

it('phone drags a section past two groups and preserves the saved groups on reload',()=>withChat(browser,async(page,server)=>{
  const {finger,saved}=await touchRail(page,server);
  const other=header(page,'Other');await other.tap();
  await finger.drop(other,header(page,'Learning'),.2);
  await expect.poll(()=>titles(page)).toEqual(['Other','Learning','Builds']);
  expect(await other.getAttribute('aria-expanded')).toBe('false');
  await finger.drop(other,header(page,'Builds'),.8);
  await expect.poll(()=>titles(page)).toEqual(['Learning','Builds','Other']);
  expect(saved.edits).toEqual([{revision:4,sections:[groups[2],groups[0],groups[1]]},{revision:5,sections:groups}]);
  await noWrites(page,server,saved,2);
  await page.reload();await open(page,server);
  expect(await titles(page)).toEqual(['Learning','Builds','Other']);
  expect(await order(inGroup(page,groups[0]))).toEqual([channel]);
},phone));

it('phone cancels invalid drops, canceled touches and a replaced source',()=>withChat(browser,async(page,server)=>{
  const {finger,saved}=await touchRail(page,server,{archive:[archivedId]});
  const source=row(page), target=header(page,'Builds');
  const destinations=[{x:5,y:25,id:1},await finger.at(source),await finger.at(page.locator('#archived summary')),
    await finger.at(page.getByText('Behind the scenes · #demo',{exact:true}))];
  for(const p of destinations){
    await finger.hold(source);await finger.aim(target);await finger.move(p);await finger.end();
    expect(await drops(page).count()).toBe(0);expect(await dialog(page).isVisible()).toBe(false);
  }
  await finger.hold(source);await finger.aim(target);await finger.cancel();
  await finger.hold(source);await finger.aim(target);
  // The browser dispatches lostpointercapture on the next pointer event.
  await page.locator('#channels').evaluate(n=>{for(let id=1;id<64;id++) if(n.hasPointerCapture(id)) n.releasePointerCapture(id);});
  await finger.aim(target);await finger.end();expect(await lift(page).count()).toBe(0);
  await finger.hold(source);await finger.aim(target);await finger.second();await finger.cancel();
  const original=await source.elementHandle();await finger.hold(source);await finger.aim(target);
  server.fake.inject(channel,'Unread update during a drag',{author:'demo/lead',woke:['owner']});
  await page.waitForFunction(node=>!node.isConnected,original);
  expect(await lift(page).count()).toBe(0);await finger.aim(target);await finger.end();
  await finger.hold(source);await finger.aim(target);
  await page.context().setOffline(true);await dom(page,'#app[data-phase="offline"]');
  expect(await lift(page).count()).toBe(0);await finger.end();
  expect(await dialog(page).isVisible()).toBe(false);expect(await drops(page).count()).toBe(0);
  await noWrites(page,server,saved,0);
  await page.context().setOffline(false);await dom(page,'#app[data-phase="live"]');
  await source.tap();await dom(page,'#app[data-pane="channel"]');
},phone));

it('phone opening a modal cancels even if dismissed before the finger lifts',()=>withChat(browser,async(page,server)=>{
  const {finger,saved}=await touchRail(page,server), picker=page.locator('#picker');
  for(const stage of ['dragging','lifted','pending']) {
    await page.evaluate(()=>document.addEventListener('pointerdown',e=>{window.heldPointer=e.pointerId;},{once:true}));
    if(stage==='pending') await finger.start(row(page));else await finger.hold(row(page));
    if(stage==='dragging') await finger.aim(header(page,'Builds'));
    await page.locator('#open-picker').press('Enter');await picker.waitFor();
    expect(await page.locator('#channels').evaluate(n=>n.hasPointerCapture(window.heldPointer))).toBe(false);
    expect(await lift(page).count()).toBe(0);expect(await drops(page).count()).toBe(0);
    await page.keyboard.press('Escape');await picker.waitFor({state:'hidden'});
    await page.clock.runFor(500);await finger.end();expect(await dialog(page).isVisible()).toBe(false);
    await noWrites(page,server,saved,0);
  }
},phone));

it.each(['reconnecting','unfolding'])('phone %s during dwell does not revive the pending contact',change=>withChat(browser,async(page,server)=>{
  const {finger,saved}=await touchRail(page,server);await finger.start(row(page));await page.clock.runFor(100);
  if(change==='reconnecting') {
    await page.context().setOffline(true);await dom(page,'#app[data-phase="offline"]');
    await page.context().setOffline(false);await dom(page,'#app[data-phase="live"] .section-head .section-options:not(:disabled)');
  } else {
    const fold=header(page,'Learning');await fold.press('Enter');expect(await row(page).isVisible()).toBe(false);
    await fold.press('Enter');
  }
  await page.clock.runFor(400);expect(await lift(page).count()).toBe(0);await finger.end();
  expect(await dialog(page).isVisible()).toBe(false);await noWrites(page,server,saved,0);
},phone));

it('phone redraws the cue when a live update replaces the drop target',()=>withChat(browser,async(page,server)=>{
  const {finger,saved}=await touchRail(page,server), target=row(page,chief), original=await target.elementHandle();
  await finger.hold(row(page));await finger.aim(target,.2);expect(await target.evaluate(n=>n.classList.contains('rail-before'))).toBe(true);
  server.fake.inject(chief,'Unread update while hovering',{author:'demo/chief',woke:['owner']});
  await page.waitForFunction(n=>!n.isConnected,original);await page.clock.runFor(16);
  expect(await target.evaluate(n=>n.classList.contains('rail-before'))).toBe(true);await finger.end();
  await expect.poll(()=>order(inGroup(page,groups[1]))).toEqual([channel,chief]);expect(saved.edits).toHaveLength(1);
  // A move and release in the same frame must not write a placement never drawn.
  await finger.hold(row(page));await finger.aim(target,.2);await finger.move(await finger.at(target,.8));await finger.end();
  expect(await options(page,'Builds').isEnabled()).toBe(true);await noWrites(page,server,saved,1);
},phone));

it('phone drop shows the 409 layout without retry or optimistic movement',()=>withChat(browser,async(page,server)=>{
  const entered=Promise.withResolvers(), release=Promise.withResolvers(), remote={revision:5,sections:[groups[2],groups[0]]};
  const {finger,saved}=await touchRail(page,server,{async beforePut(){entered.resolve();await release.promise;return remote;}});
  try {
    await finger.drop(row(page),header(page,'Builds'));await entered.promise;
    expect(await titles(page)).toEqual(['Learning','Builds','Other']);
    expect(await order(inGroup(page,groups[0]))).toEqual([channel]);
    expect(saved.edits).toEqual([{revision:4,sections:[{...groups[0],channels:[]},{...groups[1],channels:[chief,channel]},groups[2]]}]);
  } finally {release.resolve();}
  await expect.poll(()=>titles(page)).toEqual(['Other','Learning']);
  expect(await page.locator('#section-note').textContent()).toMatch(/changed on another device/);
  await page.clock.runFor(1000);await noWrites(page,server,saved,1);
},phone));

it('phone exposes focusable actions without taking row width and desktop keeps the dots',async()=>{
  await withChat(browser,async(page,server)=>{
    const {saved}=await touchRail(page,server,{archive:null});
    const source=row(page), action=page.getByRole('button',{name:/^Actions for demo lead/}), section=options(page,'Learning');
    expect(await action.count()).toBe(1);
    expect(await page.locator('#channels').ariaSnapshot()).toMatch(/button "Actions for demo lead/);
    expect((await action.boundingBox()).width).toBeLessThan(5);
    expect((await source.boundingBox()).width).toBe((await inGroup(page,groups[0]).locator('..').boundingBox()).width);
    await source.focus();await page.keyboard.press('Tab');
    expect(await active(action)).toBe(true);expect((await action.boundingBox()).width).toBeGreaterThanOrEqual(44);
    await page.keyboard.press('Enter');expect(await dialog(page).isVisible()).toBe(true);
    expect(await dialog(page).getByRole('button',{name:/^Builds/}).count()).toBe(1);
    await page.keyboard.press('Escape');expect(await active(action)).toBe(true);
    await source.press('Shift+F10');expect(await dialog(page).isVisible()).toBe(true);
    await page.keyboard.press('Escape');expect(await active(source)).toBe(true);
    await section.press('Enter');await control(dialog(page),'Move down').press('Enter');
    await expect.poll(()=>titles(page)).toEqual(['Builds','Learning','Other']);
    expect(await active(section)).toBe(true);expect(saved.edits).toHaveLength(1);
  },phone);
  for(const opts of [phone,{viewport:{width:1897,height:915}}]) await withChat(browser,async(page,server)=>{
    await touchRail(page,server,{archive:[archivedId]});
    const fold=page.locator('#archived summary');await fold.click();
    expect((await page.getByRole('button',{name:/^Restore /}).boundingBox()).width).toBeGreaterThanOrEqual(44);
    if(!opts.hasTouch) {
      expect((await options(page,'Learning').boundingBox()).width).toBeGreaterThanOrEqual(44);
      await row(page).click({button:'right'});expect(await dialog(page).isVisible()).toBe(true);
    }
  },opts);
});
