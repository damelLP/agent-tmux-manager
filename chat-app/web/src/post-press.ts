const interactive='a,button,input,textarea,select,summary,[contenteditable],.author[tabindex]';

export type Point={x:number;y:number};
type RailHold={move?(point:Point):void;end(point:Point,dragged:boolean):void;cancel():void};
type RailContact={valid():boolean;lift(point:Point):RailHold};
type Rail={rowAt(target:Element):HTMLElement|null;port:HTMLElement;captureTarget:HTMLElement;
  prepare(row:HTMLElement):RailContact|undefined};
type Contact=Point & {id:number;row:HTMLElement;phone?:RailContact};
const point=(e:PointerEvent):Point=>({x:e.clientX,y:e.clientY});
const moved=(from:Point,to:Point)=>Math.hypot(to.x-from.x,to.y-from.y)>8;

export function bindPostPress(app:HTMLElement,open:(row:HTMLElement)=>boolean,
  clock:Pick<Window,'setTimeout'|'clearTimeout'>=window, rail?:Rail) {
  const doc=app.ownerDocument, lifetime=new AbortController(), capture={capture:true,signal:lifetime.signal};
  let pending:(Contact & {timer:number})|undefined, claimed:Contact|undefined;
  let active:RailHold|undefined, latest:Point, dragged=false;
  function clear() {
    const hold=active;active=undefined;
    if(hold?.move&&claimed&&rail?.captureTarget.hasPointerCapture(claimed.id)) rail.captureTarget.releasePointerCapture(claimed.id);
    return hold;
  }
  function cancel() {
    if(pending) clock.clearTimeout(pending.timer);
    pending=undefined;clear()?.cancel();
  }
  const selected=()=>doc.getSelection()?.isCollapsed===false;
  function take(touch:Contact) {
    cancel();if(selected()||!app.contains(touch.row)) return false;
    if(touch.phone) {
      if(!touch.phone.valid()) return false;
      Object.assign(touch,latest);active=touch.phone.lift(touch);dragged=false;
    } else if(!open(touch.row)) return false;
    claimed=touch;
    // A UA that has already canceled this contact cannot capture it.
    try {if(active?.move) rail?.captureTarget.setPointerCapture(touch.id);}
    catch {cancel();}
    return true;
  }
  const rowAt=(e:Event)=>{
    const target=e.target;
    if(!(target instanceof Element)||selected()) return;
    const row=rail?.rowAt(target)??(!target.closest(interactive)?target.closest<HTMLElement>('.msg'):null);
    return row&&app.contains(row)?row:undefined;
  };
  doc.addEventListener('pointerdown',e=>{
    cancel();if(!e.isPrimary) return;
    claimed=undefined;
    if(e.pointerType!=='touch') return;
    const row=rowAt(e);if(!row) return;
    const phone=rail?.prepare(row);
    if(phone&&!phone.valid()) return;
    const touch={...point(e),row,id:e.pointerId,phone};
    latest=touch;pending={...touch,timer:clock.setTimeout(()=>take(touch),500)};
  },capture);
  doc.addEventListener('pointermove',e=>{
    const p=point(e);
    if(pending?.id===e.pointerId) {if(moved(pending,p)) cancel();else latest=p;}
    if(!active||claimed?.id!==e.pointerId) return;
    if(!claimed.phone?.valid()) cancel();
    else if(dragged||moved(claimed,p)) {dragged=true;latest=p;active.move?.(p);}
  },capture);
  doc.addEventListener('pointerup',e=>{
    if(pending?.id===e.pointerId) cancel();
    if(!active||claimed?.id!==e.pointerId) return;
    const p=point(e), hold=clear();
    if(claimed.phone?.valid()) hold?.end(p,dragged||moved(claimed,p));
    else hold?.cancel();
  },capture);
  const lost=(e:PointerEvent)=>{if(pending?.id===e.pointerId||claimed?.id===e.pointerId) cancel();};
  doc.addEventListener('pointercancel',lost,capture);
  rail?.captureTarget.addEventListener('lostpointercapture',e=>{if(e.target===rail.captureTarget) lost(e);},capture);
  // Capture alone does not stop pan. Listen before touchstart, but only arbitrate a claimed rail drag.
  rail?.port.addEventListener('touchmove',e=>{if(active?.move&&e.cancelable&&e.touches.length===1) e.preventDefault();},
    {...capture,passive:false});
  doc.addEventListener('scroll',e=>{if(!active?.move||e.target!==rail?.port) cancel();},capture);
  doc.addEventListener('visibilitychange',cancel,capture);
  window.addEventListener('resize',cancel,capture);
  doc.addEventListener('selectionchange',()=>{if(selected()) cancel();},capture);
  // Let native selection win if it starts before the sheet. Never suppress a link hold.
  doc.addEventListener('selectstart',e=>{
    if(claimed&&e.target instanceof Node&&claimed.row.contains(e.target)) e.preventDefault();
    else cancel();
  },capture);
  doc.addEventListener('contextmenu',e=>{
    const row=rowAt(e), hold=pending??claimed;
    // Native touch contextmenu (including a mouse-shaped event) must not open before release.
    if(hold?.phone&&hold.row===row) {e.preventDefault();return;}
    if(e.pointerType==='touch') {
      if(claimed?.id===e.pointerId||(pending?.id===e.pointerId&&pending.row===row&&take(pending))) e.preventDefault();
      else cancel();
    } else if(e.button===2&&row&&open(row)) e.preventDefault();
  },capture);
  // The synthesized click can hit the new modal/backdrop, not the touched row.
  doc.addEventListener('click',e=>{
    if(e.pointerType==='touch'&&claimed?.id===e.pointerId) {
      claimed=undefined;e.preventDefault();e.stopImmediatePropagation();
    }
  },capture);
  function check() {
    const phone=pending?.phone??(active&&claimed?.phone);
    if(phone&&!phone.valid()) {if(pending) claimed=pending;cancel();}
    else if(dragged) active?.move?.(latest);
  }
  // showModal moves focus into the dialog even when there is no view render.
  for(const event of ['focusin','toggle']) doc.addEventListener(event,check,capture);
  return {cancel,check,dispose(){cancel();lifetime.abort();}};
}
