import { afterAll, beforeAll, expect, test } from 'vitest';
import { frame, launch, openChannel, openThread, waitForPost, withChat } from './message-rig.mjs';

let browser;
beforeAll(async()=>{browser=await launch();});
afterAll(async()=>{await browser?.close();});

const confinedPhoto=dialog=>dialog.evaluate(d=>{
  const img=d.querySelector('img'), style=getComputedStyle(d), photo=getComputedStyle(img);
  const box=d.getBoundingClientRect(), rendered=img.getBoundingClientRect();
  return {
    border:style.borderWidth,
    outline:style.outlineStyle, shadow:style.boxShadow, imageBorder:photo.borderWidth,
    surround:style.backgroundColor,
    fits:box.left>=0&&box.top>=0&&box.right<=innerWidth&&box.bottom<=innerHeight&&
      d.scrollWidth===d.clientWidth&&d.scrollHeight===d.clientHeight,
    natural:[img.naturalWidth,img.naturalHeight], rendered:[rendered.width,rendered.height],
  };
});

async function landscape(page,server) {
  const image=Buffer.from(await page.evaluate(()=>{
    const c=document.createElement('canvas');c.width=800;c.height=480;const ctx=c.getContext('2d');
    const g=ctx.createLinearGradient(0,0,800,480);g.addColorStop(0,'#18495b');g.addColorStop(1,'#dbab57');
    ctx.fillStyle=g;ctx.fillRect(0,0,800,480);ctx.fillStyle='white';ctx.font='32px monospace';ctx.fillText('Look here',490,200);
    return c.toDataURL().split(',')[1];
  }),'base64');
  server.control.http=(req,res)=>{if(!req.url.startsWith('/file?')) return false;
    res.writeHead(200,{'Content-Type':'image/png','Content-Length':image.length}).end(req.method==='HEAD'?undefined:image);return true;};
  const root=server.fake.inject('demo','Landscape',{attachments:['/fixture/map.png']});
  server.fake.inject('demo','Reply',{thread:root.id});await openChannel(page,server);
  return root.id;
}
const mobile={viewport:{width:412,height:915},isMobile:true,hasTouch:true};
test('trusted photo pinch and rebased drag move the image, not the viewport',()=>withChat(browser,async(page,server)=>{
  await landscape(page,server);
  const trigger=page.getByRole('button',{name:'map.png',exact:true});await trigger.click();
  const img=page.locator('#full-photo');await img.evaluate(i=>i.decode());await frame(page);
  const initial=await img.boundingBox(), cdp=await page.context().newCDPSession(page);
  await cdp.send('Emulation.setTouchEmulationEnabled',{enabled:true,maxTouchPoints:5});
  const y=initial.y+initial.height/2,p=(id,x)=>({id,x,y}), send=async(type,...touchPoints)=>{
    await cdp.send('Input.dispatchTouchEvent',{type,touchPoints});await frame(page);
  };
  const a=p(1,140),b=p(2,200),b2=p(2,260);
  if(process.env.ATM_CHAT_TEST_SHOTS) await page.screenshot({path:`${process.env.ATM_CHAT_TEST_SHOTS}/fitted.png`});
  await send('touchStart',a);await send('touchStart',a,b);await send('touchMove',a,b2);
  const zoomed=await img.boundingBox();expect(zoomed.width).toBeCloseTo(initial.width*2,0);
  expect(zoomed.x).toBeCloseTo(-140,0);expect(await page.evaluate(()=>visualViewport.scale)).toBe(1);
  if(process.env.ATM_CHAT_TEST_SHOTS) await page.screenshot({path:`${process.env.ATM_CHAT_TEST_SHOTS}/zoomed.png`});
  await send('touchStart',a,b2,p(3,320));await send('touchMove',a,b2,p(3,350));
  expect(await img.boundingBox()).toEqual(zoomed);await send('touchEnd',b2);
  expect(await img.boundingBox()).toEqual(zoomed);await send('touchMove',p(1,160),p(3,350));
  expect((await img.boundingBox()).x).toBeCloseTo(zoomed.x+20,0);expect((await img.boundingBox()).width).toBe(zoomed.width);
  await send('touchEnd',p(3,350));
  const held=await img.boundingBox();await send('touchCancel');expect(await img.boundingBox()).toEqual(held);
  await send('touchStart',a);await send('touchMove',p(1,130));await page.setViewportSize({width:915,height:412});
  await frame(page);await send('touchEnd');const rotated=await img.boundingBox();
  expect(rotated.height).toBeCloseTo(368,0);expect(await img.evaluate(i=>i.offsetWidth/i.getBoundingClientRect().width)).toBeCloseTo(1,2);
  await page.getByRole('button',{name:'Back to conversation'}).click();await trigger.click();
  expect(await img.boundingBox()).toEqual(rotated);
},mobile));
test('native black-surround pinch and mixed starts do not zoom the image',()=>withChat(browser,async(page,server)=>{
  await landscape(page,server);await page.getByRole('button',{name:'map.png',exact:true}).click();
  const img=page.locator('#full-photo');await img.evaluate(i=>i.decode());const rect=await img.boundingBox();
  expect(await img.evaluate(i=>getComputedStyle(i).touchAction)).toBe('none');
  const cdp=await page.context().newCDPSession(page);await cdp.send('Emulation.setTouchEmulationEnabled',{enabled:true,maxTouchPoints:5});
  for(const mixed of [true,false]) {
    for(const [i,half] of [20,40,70,110].entries()) {
      await cdp.send('Input.dispatchTouchEvent',{type:i?'touchMove':'touchStart',touchPoints:[{id:1,x:206-half,y:mixed?455:150},{id:2,x:206+half,y:150}]});await frame(page);
    }
    await cdp.send('Input.dispatchTouchEvent',{type:'touchEnd',touchPoints:[]});await frame(page);
    expect((await img.boundingBox()).width).toBe(rect.width);
    if(mixed) await cdp.send('Emulation.setPageScaleFactor',{pageScaleFactor:1});
  }
  expect(await page.evaluate(()=>visualViewport.scale)).toBeGreaterThan(1);
},mobile));

async function zoomedTapFixture(page,server) {
  await landscape(page,server);await page.getByRole('button',{name:'map.png',exact:true}).click();
  const img=page.locator('#full-photo');await img.evaluate(i=>i.decode());await frame(page);
  await page.getByRole('button',{name:'Zoom in'}).click();
  const box=await page.locator('#photo-stage').boundingBox(), x=box.x+box.width/2, y=box.y+box.height/2;
  const point=(id,dx,atY=y)=>({id,x:x+dx,y:atY}), geometry=()=>img.evaluate(i=>{
    const {x,y,width,height}=i.getBoundingClientRect();return {x,y,width,height,scale:visualViewport.scale};
  });
  await page.evaluate(()=>{
    window.photoContacts=[];
    for(const type of ['pointerdown','pointerup','pointercancel']) document.addEventListener(type,e=>{
      if(e.pointerType==='touch') window.photoContacts.push([e.type,e.pointerId,e.target.id,e.isTrusted]);
    },true);
  });
  const cdp=await page.context().newCDPSession(page);
  await cdp.send('Emulation.setTouchEmulationEnabled',{enabled:true,maxTouchPoints:5});
  const send=async(type,...touchPoints)=>{await cdp.send('Input.dispatchTouchEvent',{type,touchPoints});await frame(page);};
  return {point,geometry,send,contacts:()=>page.evaluate(()=>window.photoContacts)};
}

test.each(['image','surround'])('a stationary mixed touch starting on the %s does not recenter at 2x',first=>withChat(browser,async(page,server)=>{
  const {point,geometry,send,contacts}=await zoomedTapFixture(page,server), before=await geometry();
  const photo=point(1,-70), surround=point(2,0,before.y/2), ordered=first==='image'?[photo,surround]:[surround,photo];
  await send('touchStart',ordered[0]);await send('touchStart',...ordered);
  if(first==='surround') {await send('touchEnd',surround);expect(await geometry()).toEqual(before);}
  await send('touchEnd');
  const events=await contacts(), targets=first==='image'?['full-photo','photo-stage']:['photo-stage','full-photo'];
  expect(events.filter(([type])=>type==='pointerdown').map(([, ,target,trusted])=>[target,trusted])).toEqual(targets.map(id=>[id,true]));
  expect(events.filter(([type])=>type==='pointerup').map(([, ,target])=>target)).toEqual(targets);
  expect(events.filter(([type])=>type==='pointercancel')).toEqual([]);
  expect(await geometry()).toEqual(before);
},mobile));

test('a new contact is not a tap while the ignored third finger is still down',()=>withChat(browser,async(page,server)=>{
  const {point,geometry,send,contacts}=await zoomedTapFixture(page,server), before=await geometry();
  const [a,b,c,d]=[-86,-26,54,-71].map((dx,i)=>point(i+1,dx));
  await send('touchStart',a,b);await send('touchStart',a,b,c);await send('touchEnd',a,b);
  expect(await geometry()).toEqual(before);
  await send('touchStart',c,d);await send('touchEnd',d);
  const events=await contacts(), downs=events.filter(([type])=>type==='pointerdown');
  expect(downs.map(([, ,target,trusted])=>[target,trusted])).toEqual(Array(4).fill(['full-photo',true]));
  expect(events.filter(([type])=>type==='pointerup').map(([,id])=>id)).toEqual([downs[0][1],downs[1][1],downs[3][1]]);
  expect(events.filter(([type])=>type==='pointercancel')).toEqual([]);
  const held=await geometry();await send('touchEnd');
  expect(held).toEqual(before);expect(await geometry()).toEqual(before);
},mobile));

test('one trusted stationary tap at 2x centers the detail after a multi-touch gesture ends',()=>withChat(browser,async(page,server)=>{
  const {point,geometry,send,contacts}=await zoomedTapFixture(page,server), before=await geometry();
  await send('touchStart',point(1,-25,before.y/2),point(2,25,before.y/2));await send('touchEnd');
  expect(await geometry()).toEqual(before);
  await send('touchStart',point(1,-70));await send('touchEnd');
  const events=await contacts();
  expect(events.slice(-2).map(([type, ,target,trusted])=>[type,target,trusted])).toEqual([
    ['pointerdown','full-photo',true],['pointerup','full-photo',true],
  ]);
  const {x,width,height,scale}=await geometry();
  expect(x).toBeCloseTo(before.x+70,0);
  expect({width,height,scale}).toEqual({width:before.width,height:before.height,scale:before.scale});
},mobile));

test('thread controls, tap, keyboard and one-slot Back preserve the thread',()=>withChat(browser,async(page,server)=>{
  const root=await landscape(page,server);await openThread(page,root);
  const trigger=page.locator('#replies').getByRole('button',{name:'map.png'}), draft=page.locator('#thread-form textarea');await draft.fill('kept');
  const url=page.url(), state=()=>page.evaluate(()=>history.state), origin=await state();
  await trigger.click();const img=page.locator('#full-photo');await img.evaluate(i=>i.decode());
  const controls=['Zoom in','Zoom out','Back to thread'].map(name=>page.getByRole('button',{name,exact:true}));
  for(const c of controls){const box=await c.boundingBox();expect(Math.min(box.width,box.height)).toBeGreaterThanOrEqual(44);}
  const rect=await img.boundingBox();await controls[0].press('Enter');const bigger=await img.boundingBox();expect(bigger.width).toBeCloseTo(rect.width*2,0);
  const stage=page.getByRole('region',{name:'Photo'});await stage.press('ArrowRight');expect((await img.boundingBox()).x).toBeLessThan(bigger.x);
  await page.touchscreen.tap(130,455);expect((await img.boundingBox()).x).toBeGreaterThan(bigger.x);
  await controls[1].press('Space');expect(await img.boundingBox()).toEqual(rect);
  for(const mode of ['button','Escape','history']) {
    if(mode!=='button') await trigger.click();
    const requests=server.frames.filter(f=>f.method==='channel.history').length;
    const position=await page.locator('#thread-log').evaluate(e=>e.scrollTop);
    if(mode==='button') await controls[2].click();else if(mode==='Escape') await page.keyboard.press('Escape');else await page.evaluate(()=>history.back());
    await page.locator('#photo-view').waitFor({state:'hidden'});expect(await state()).toEqual(origin);
    expect(await page.locator('#thread-log').evaluate(e=>e.scrollTop)).toBe(position);
    expect(page.url()).toBe(url);expect(await draft.inputValue()).toBe('kept');expect(await trigger.evaluate(b=>b===document.activeElement)).toBe(true);
    expect(server.frames.filter(f=>f.method==='channel.history').length).toBe(requests);
  }
  await page.evaluate(()=>new Promise(done=>{addEventListener('popstate',()=>done(),{once:true});history.forward();}));
  expect(await img.getAttribute('src')).toBe(null);await page.reload();expect(await img.getAttribute('src')).toBe(null);
},mobile));

test('a tiny source stays native-sized and photo chrome clears the safe area',()=>withChat(browser,async(page,server)=>{
  const gif=Buffer.from('R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7','base64');
  server.control.http=(req,res)=>{if(!req.url.startsWith('/file?')) return false;res.writeHead(200,{'Content-Type':'image/gif'}).end(gif);return true;};
  const id=server.fake.inject('demo','Tiny fixture',{attachments:['/fixture/tiny.gif']}).id;await openChannel(page,server);
  const cdp=await page.context().newCDPSession(page);await cdp.send('Emulation.setSafeAreaInsetsOverride',{insets:{top:47,bottom:34,left:12,right:12}});
  const trigger=(await waitForPost(page,id)).getByRole('button',{name:'tiny.gif'});await trigger.click();
  const img=page.locator('#full-photo');await img.evaluate(i=>i.decode());const box=await img.boundingBox();
  expect([box.width,box.height]).toEqual([1,1]);const back=page.getByRole('button',{name:'Back to conversation'});
  expect(await back.boundingBox()).toMatchObject({x:12,y:47});
  await page.getByRole('button',{name:'Zoom in'}).click();expect((await img.boundingBox()).width).toBe(2);
  // A BFCache pagehide does not unload the document. Do not leave media or a capture in it.
  await page.evaluate(()=>dispatchEvent(new PageTransitionEvent('pagehide',{persisted:true})));
  expect(await img.getAttribute('src')).toBe(null);expect(await page.locator('#photo-view').getAttribute('aria-label')).toBe('Attachment');
  await trigger.click();await img.evaluate(i=>i.decode());expect(await img.boundingBox()).toEqual(box);
  await back.click();expect(await trigger.evaluate(b=>b===document.activeElement)).toBe(true);
},mobile));
test('an unexpected lost capture cancels both fingers without a tap, keeping the bounded frame',()=>withChat(browser,async(page,server)=>{
  await landscape(page,server);await page.getByRole('button',{name:'map.png'}).click();
  const img=page.locator('#full-photo');await img.evaluate(i=>i.decode());await frame(page);
  await page.getByRole('button',{name:'Zoom in'}).click();
  const cdp=await page.context().newCDPSession(page);const send=async(type,...xs)=>{
    await cdp.send('Input.dispatchTouchEvent',{type,touchPoints:xs.map((x,i)=>({id:i+1,x,y:455}))});await frame(page);
  };
  await img.evaluate(i=>i.addEventListener('pointerdown',e=>i.dataset.first=e.pointerId,{once:true}));
  await send('touchStart',120,180);await send('touchMove',125,195);const held=await img.boundingBox();
  await img.evaluate(i=>i.releasePointerCapture(Number(i.dataset.first)));
  // Dispatch the released pointer first: pending loss arrives before its next move.
  await send('touchMove',130,195);await send('touchMove',135,215);await send('touchEnd');expect(await img.boundingBox()).toEqual(held);
},mobile));
test('an outstanding Files photo GET cannot populate another attachment after dismissal or identity refusal',()=>withChat(browser,async(page,server)=>{
  await landscape(page,server);await page.locator('#open-details').click();const files=page.locator('#details');
  const trigger=files.getByRole('button',{name:/^map.png/});await trigger.locator('img').evaluate(i=>i.decode());
  const old=server.control.http, arrived=Promise.withResolvers(), resumed=Promise.withResolvers();
  server.control.http=(req,res)=>{if(req.method==='GET'&&req.url.includes('map.png')&&!req.url.includes('thumb')) {arrived.resolve();resumed.promise.then(()=>{if(!res.destroyed) old(req,res);});return true;}return old(req,res);};
  await trigger.click();await arrived.promise;
  try {
    const view=page.locator('#photo-view'), img=view.locator('img');await view.getByRole('button',{name:'Back to Files'}).click();
    await view.waitFor({state:'hidden'});await trigger.click();server.control.health='identity';server.control.blocked=true;server.disconnect();
    await page.waitForSelector('#app[data-phase=identity]');resumed.resolve();await frame(page);
    expect(await view.isVisible()).toBe(false);expect(await img.getAttribute('src')).toBe(null);
  } finally {resumed.resolve();}
},mobile));

const scenarios=[
  {width:360,height:780,colorScheme:'dark',size:[360,640]},
  {width:1280,height:800,colorScheme:'light',size:[425,756]},
];
test.each(scenarios)('enlarged photos have no visible frame at $width CSS px ($colorScheme preference)',
  ({width,height,colorScheme,size})=>withChat(browser,async(page,server)=>{
    const png=Buffer.from(await page.evaluate(()=>{
      const canvas=document.createElement('canvas');canvas.width=540;canvas.height=960;
      const ctx=canvas.getContext('2d');ctx.fillStyle='#345567';ctx.fillRect(0,0,540,960);
      return canvas.toDataURL('image/png').split(',')[1];
    }),'base64');
    const prefix='/fixture/photo-frame/', names=['fixture-phone.png','fixture.md','fixture.txt'];
    const files=new Map([
      [prefix+names[0],['image/png',png]],
      [prefix+names[1],['text/plain','# Fixture notes']],
      [prefix+names[2],['text/plain','Fixture text']],
    ]);
    server.control.http=(req,res)=>{
      const url=new URL(req.url,server.origin), file=files.get(url.searchParams.get('p'));
      if(url.pathname!=='/file'||!file) return false;
      const [type,bytes]=file;
      res.writeHead(200,{'Content-Type':type,'Content-Length':Buffer.byteLength(bytes)});
      res.end(req.method==='HEAD'?undefined:bytes);return true;
    };
    const post=server.fake.inject('demo','Synthetic example files',{attachments:[...files.keys()]});
    await openChannel(page,server);
    const row=await waitForPost(page,post.id), filesPane=page.locator('#details');
    const dialog=page.getByRole('dialog',{name:names[0],exact:true});
    for(const [scope,label] of [[row,'conversation'],[filesPane,'Files']]) {
      if(label==='Files') await page.getByRole('button',{name:/^Details for /}).click();
      const close=dialog.getByRole('button',{name:`Back to ${label}`,exact:true});
      const trigger=scope.getByRole('button',{name:/^fixture-phone\.png/});
      const thumb=trigger.locator('img');
      await thumb.scrollIntoViewIfNeeded();await thumb.evaluate(img=>img.decode());
      await trigger.click();await dialog.getByRole('img').evaluate(img=>img.decode());await frame(page);
      const {border,outline,shadow,imageBorder,surround,fits,natural,rendered}=await confinedPhoto(dialog);
      expect(await dialog.boundingBox()).toEqual({x:0,y:0,width,height});
      expect([border,outline,shadow,imageBorder]).toEqual(['0px','none','none','0px']);
      expect(surround).toBe('rgb(0, 0, 0)');
      expect(fits).toBe(true);
      expect(natural).toEqual([540,960]);
      expect(rendered.map(Math.round)).toEqual(size);
      expect(rendered[0]/rendered[1]).toBeCloseTo(9/16,3);
      await page.evaluate(()=>history.back());await dialog.waitFor({state:'hidden'});
      expect(await trigger.evaluate(b=>b===document.activeElement)).toBe(true);
      await trigger.click();await close.click();await dialog.waitFor({state:'hidden'});
      expect(await trigger.evaluate(b=>b===document.activeElement)).toBe(true);
      await trigger.press('Enter');
      expect(await close.evaluate(b=>{
        const style=getComputedStyle(b);
        return [b===document.activeElement,b.matches(':focus-visible'),style.outlineStyle,style.outlineWidth];
      })).toEqual([true,true,'solid','2px']);
      await page.keyboard.press('Escape');await dialog.waitFor({state:'hidden'});
      expect(await trigger.evaluate(b=>b===document.activeElement)).toBe(true);
    }
    // These share the attachment dialog. Check them after closing a photo.
    for(const [name,copy,border] of [
      ['md','Fixture notes','1px solid rgb(47, 53, 80)'],['txt','Fixture text','3px solid rgb(255, 255, 255)'],
    ]) {
      await filesPane.getByRole('button',{name:new RegExp(`^fixture\\.${name}`)}).click();
      const other=page.getByRole('dialog',{name:`fixture.${name}`,exact:true});
      await other.getByText(copy,{exact:true}).waitFor();
      expect(await other.evaluate(el=>getComputedStyle(el).border)).toBe(border);
      await other.getByRole('button',{name:'Close',exact:true}).click();
      await other.waitFor({state:'hidden'});
    }
  },{viewport:{width,height},colorScheme,isMobile:width<600,hasTouch:width<600}));
