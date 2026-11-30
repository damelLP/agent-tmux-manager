// With the local Chromium seal from README.md and both web builds available:
// node test/local/shell-cache-upgrade.mjs /path/to/pre-policy/dist
// node test/local/shell-cache-upgrade.mjs /path/to/sections/dist --from-sections
import assert from 'node:assert/strict';
import {pathToFileURL} from 'node:url';
import {rig} from './rig.mjs';

const oldDist=process.argv[2];
assert.ok(oldDist,'pass an unmodified web build from before the combined shell policy');
assert.ok(process.argv[3]===undefined||process.argv[3]==='--from-sections','expected --from-sections or no option');
const ancestorPolicy="frame-ancestors 'none'", header='content-security-policy';
const beforePolicy=process.argv[3]==='--from-sections'?ancestorPolicy:null;
const policy=`${ancestorPolicy}; frame-src https://fixture.invalid/dashboard/pages/`;
const aliases=['/','/index.html'];
const {chromium}=await import(pathToFileURL(process.env.ATM_CHAT_TEST_PLAYWRIGHT).href);
const server=await rig(oldDist);
function servePolicy(value) {
  server.control.http=(req,res)=>{
    if(value!==null&&aliases.includes(req.url)) res.setHeader(header,value);
    return false;
  };
}
servePolicy(beforePolicy);
let browser;
try {
  browser=await chromium.launch({args:['--disable-background-networking','--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1']});
  const context=await browser.newContext();
  const page=await context.newPage();
  const shellCaches=()=>page.evaluate(async()=>(await caches.keys()).filter(k=>k.startsWith('atm-chat-shell-')));
  await page.goto(server.origin);
  await page.evaluate(async()=>{
    await navigator.serviceWorker.ready;
    if(!navigator.serviceWorker.controller) await new Promise(done=>navigator.serviceWorker.addEventListener('controllerchange',done,{once:true}));
  });
  const before=await page.reload();
  assert.ok(before.fromServiceWorker());
  assert.equal(await before.headerValue(header),beforePolicy,'the installed shell must have the old header state');
  const oldCaches=await shellCaches();
  assert.equal(oldCaches.length,1);

  server.publish(process.env.ATM_CHAT_TEST_DIST??'dist');
  servePolicy(policy);
  for(const path of aliases) {
    const direct=await context.request.get(server.origin+path);
    assert.equal(direct.status(),200);
    assert.equal(direct.headers()[header],policy,`${path} must carry the updated network header`);
  }
  const state=await page.evaluate(async()=>{
    const registration=await navigator.serviceWorker.getRegistration();
    await registration.update();
    const worker=registration.waiting??registration.installing;
    if(!worker) return 'unchanged';
    return new Promise(resolve=>{
      function check(){
        if(['installed','redundant'].includes(worker.state)) {
          worker.removeEventListener('statechange',check);
          resolve(worker.state);
        }
      }
      worker.addEventListener('statechange',check);check();
    });
  });
  assert.notEqual(state,'redundant','the replacement shell failed to install');
  if(state==='installed') {
    const reload=page.waitForEvent('framenavigated',frame=>frame===page.mainFrame());
    await page.locator('#update-reload').click();
    await reload;
  }
  await context.setOffline(true);
  for(const path of aliases) {
    const response=await page.goto(server.origin+path);
    assert.equal(response.status(),200);
    assert.ok(response.fromServiceWorker(),`${path} must still work offline from the shell cache`);
    assert.equal(await response.headerValue(header),policy,`${path} is still serving old shell headers (update: ${state})`);
  }
  const remaining=await shellCaches();
  assert.equal(remaining.length,1);
  assert.ok(!oldCaches.includes(remaining[0]),'the old static shell cache must be retired');
  console.log(`Chromium ${browser.version()}: upgraded shell cache keeps framing policy on both offline aliases`);
} finally {
  try {await browser?.close();} finally {await server.close();}
}
