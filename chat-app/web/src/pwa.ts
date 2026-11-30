const subscription='/notify/subscription';
function settings(init?:RequestInit) {
  return fetch(subscription,{cache:'no-store',mode:'same-origin',redirect:'error',signal:AbortSignal.timeout(5000),...init});
}

async function bounded<T>(operation:Promise<T>) {
  let timer:number|undefined;
  try {return await Promise.race([operation,new Promise<never>((_,reject)=>{timer=window.setTimeout(reject,8000);})]);}
  finally {window.clearTimeout(timer);}
}

function notifications(reg:ServiceWorkerRegistration) {
  const button=document.querySelector<HTMLButtonElement>('#notifications');
  if(!button||!('Notification' in window)||!reg.pushManager) return;
  let config:{key:string;endpoint:string|null}|undefined, local:PushSubscription|null, busy=false;
  const matching=()=>!!local&&local.endpoint===config?.endpoint;
  const refresh=async(toggle=false)=>{
    if(busy) return;
    busy=button.disabled=true;
    try {
      if(toggle&&config) {
        const on=!matching();
        if(!on||Notification.permission==='granted'||await Notification.requestPermission()==='granted') {
          // A bridge-pruned endpoint can still be registered in the browser.
          if(on&&local) await bounded(local.unsubscribe());
          const sub=on?await bounded(reg.pushManager.subscribe({userVisibleOnly:true,applicationServerKey:config.key})):local;
          if(sub) {
            const r=await settings({method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({endpoint:sub.endpoint,on})});
            if(!r.ok) throw Error();
            if(!on) await bounded(sub.unsubscribe());
          }
        }
      }
      const r=await settings();
      if(!r.ok) throw Error();
      config=await r.json(); local=await reg.pushManager.getSubscription();button.hidden=false;
      const on=matching()&&Notification.permission==='granted';
      button.textContent=`Notifications: ${on?'On':Notification.permission==='denied'?'Blocked':'Off'}`;
    } catch {config=undefined;button.textContent='Notifications unavailable';}
    finally {busy=false;button.disabled=!matching()&&Notification.permission==='denied';}
  };
  button.onclick=()=>void refresh(true);
  addEventListener('online',()=>void refresh());
  document.addEventListener('visibilitychange',()=>{if(!document.hidden) void refresh();});
  void refresh();
}

export function registerPwa(blocker:()=>string|undefined,prepareReload:()=>boolean,draftBlock:()=>string|undefined,discardResume:()=>void) {
  if(!import.meta.env.PROD || !('serviceWorker' in navigator)) return;
  const banner=document.getElementById('update-banner'), reload=document.getElementById('update-reload');
  if(!banner||!(reload instanceof HTMLButtonElement)) return;
  const sw=navigator.serviceWorker, status=banner.querySelector('strong'), ready=status?.textContent??'';
  let feedback:(()=>string|undefined)|undefined;
  const explain=(text=ready)=>{if(status&&status.textContent!==text) status.textContent=text;if(text===ready) feedback=undefined;};
  void sw.register('/sw.js',{updateViaCache:'none'}).then(reg=>{
    let accepting:ServiceWorker|null=null;
    const pending=()=>accepting&&accepting.state!=='redundant'&&(!reg.waiting||reg.waiting===accepting);
    const abandon=()=>{if(accepting){accepting=null;discardResume();}};
    const reflect=()=>{if(accepting!==sw.controller&&!pending()) abandon();banner.hidden=!reg.waiting||!sw.controller;reload.disabled=!!accepting;
      if(banner.hidden) {if(!feedback) explain();} else if(feedback) explain(feedback());};
    function check() {void reg.update().catch(()=>{});reflect();}
    reg.addEventListener('updatefound',()=>reg.installing?.addEventListener('statechange',reflect));
    addEventListener('online',check);
    document.addEventListener('visibilitychange',()=>{if(document.visibilityState==='visible') check();});
    sw.addEventListener('controllerchange',()=>{if(accepting&&sw.controller===accepting){accepting=null;location.reload();}else reflect();});
    reload.addEventListener('click',()=>{
      const worker=reg.waiting;if(!worker||accepting) return reflect();
      const reason=blocker();
      if(reason||!prepareReload()) {feedback=()=>blocker()??draftBlock();return explain(reason??draftBlock());}
      explain();accepting=worker;reload.disabled=true;worker.addEventListener('statechange',reflect);
      try {worker.postMessage('activate');} catch {abandon();reflect();explain('Update did not start. Tap Reload to try again.');}
    });
    check();
    void sw.ready.then(notifications);
  }).catch(()=>{});
  return ()=>{if(feedback) explain(feedback());};
}
