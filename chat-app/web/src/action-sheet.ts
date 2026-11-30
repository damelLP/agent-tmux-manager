type Icon='archive'|'reply'|'copy'|'edit'|'remove'|'folder'|'add'|'retry';
export function choice(b:HTMLButtonElement,icon:Icon) {
  b.classList.add('sheet-choice');if(icon==='remove') b.classList.add('destructive');
  const icons=document.querySelector<HTMLTemplateElement>('#sheet-icons')!.content.querySelector('svg')!;
  const art=icons.cloneNode(false) as SVGSVGElement;art.append(icons.querySelector(`.${icon}`)!.cloneNode());b.prepend(art);return b;
}
export function tiles(...buttons:HTMLButtonElement[]) {
  const group=document.createElement('div');group.className='sheet-tiles';group.append(...buttons);return group;
}
export function actionSheet(dialog:HTMLDialogElement,panel:HTMLElement,dismiss:()=>void) {
  const frame=document.querySelector<HTMLTemplateElement>('#sheet-frame')!.content.cloneNode(true) as DocumentFragment;
  const grab=frame.querySelector('div')!, close=frame.querySelector('button')!;close.onclick=dismiss;
  let origin:HTMLElement|undefined, events:AbortController|undefined, start:PointerEvent|undefined;
  grab.onpointerdown=e=>{if(e.isPrimary&&!e.button) {start=e;grab.setPointerCapture(e.pointerId);}};
  grab.onlostpointercapture=()=>{start=undefined;};
  grab.onpointerup=e=>{if(start?.pointerId===e.pointerId&&e.clientY-start.clientY>=48&&e.clientY-start.clientY>Math.abs(e.clientX-start.clientX)) dismiss();};
  function clear() {
    events?.abort();origin?.classList.remove('sheet-origin');origin=undefined;
    dialog.classList.remove('action-sheet');
  }
  return {clear,checkAnchor(replacement:(row:HTMLElement)=>HTMLElement|null){
    if(!origin||origin.isConnected) return;
    const next=replacement(origin);
    if(!next?.checkVisibility()) return dismiss();
    origin.classList.remove('sheet-origin');origin=next;next.classList.add('sheet-origin');
  },show(anchor:HTMLElement,...controls:HTMLElement[]) {
    clear();origin=anchor;anchor.classList.add('sheet-origin');dialog.classList.add('action-sheet');
    panel.replaceChildren(grab,...controls,close);events=new AbortController();const {signal}=events;
    // The opening touch ends over the new backdrop. Only a fresh outside press should dismiss.
    let outside=false;dialog.addEventListener('pointerdown',e=>{outside=e.target===dialog;},{signal});
    dialog.addEventListener('click',e=>{if(outside&&e.target===dialog) dismiss();},{signal});
    // Native dialog cancel handles platform Back. Also consume cancellable in-app Back traversals, without adding a history entry.
    const nav=(window as Window & {navigation?:EventTarget & {currentEntry:NavigationHistoryEntry}}).navigation;
    nav?.addEventListener('navigate',event=>{
      const e=event as Event & {navigationType:string;destination:{index:number}};
      if(e.cancelable&&e.navigationType==='traverse'&&e.destination.index<nav.currentEntry.index) {e.preventDefault();dismiss();}
    },{signal});
    dialog.addEventListener('keydown',e=>{
      if(e.repeat&&e.key==='Enter') {e.preventDefault();return;}
      const first=panel.querySelector<HTMLButtonElement>('button:not(:disabled)');
      if(e.key==='Tab'&&document.activeElement===(e.shiftKey?first:close)) {e.preventDefault();(e.shiftKey?close:first)?.focus();}
    },{signal});
    dialog.showModal();
  }};
}
