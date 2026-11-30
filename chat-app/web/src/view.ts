import { allowedOptions, canMutate, decisionBusy, decisionFailure, detailsTabs, incomingOwnerMention, isConversationPane, matchesAction, maxPhotos, provisionalPick, roots, sameView, scopeKey, threadHead, timeline } from './state.ts';
import { readDashboard } from './dashboard.ts';
import type { DashboardEntry } from './dashboard.ts';
import { detailFiles } from './detail-files.ts';
import type { DetailFile } from './detail-files.ts';
import type { ChatState, DecisionAction, OutboxItem, Phase } from './state.ts';
import type { ChatActivation, SessionIO, UiInput } from './session.ts';
import { enterAction, mentionChoices, mentionRange, plainKey, sendControl } from './composer.ts';
import { parseMessage, quoteDraftRows } from './markup.ts';
import { pageUrl, type Previews } from './previews.ts';
import type { Markup } from './markup.ts';
import { continuesMessage } from './message-group.ts';
import type { GroupRow } from './message-group.ts';
import { fileDetails, fileText, fileUrl, isPhoto, preparePick, preview } from './photos.ts';
import { zoom } from './photo-zoom.ts';
import type { Contact } from './photo-zoom.ts';
import { bindPull } from './pull.ts';
import { bindPostPress } from './post-press.ts';
import { preserveScroll } from './scroll.ts';
import { backstageProject, pickerResults, seatName, seatRole } from './sidebar.ts';
import { createArchive } from './archive.ts';
import { createSections, editSections, projectSections } from './sections.ts';
import { beginSidebarDrag } from './sidebar-drag.ts';
import { actionSheet, choice, tiles } from './action-sheet.ts';
import { sectionMenu } from './section-menu.ts';
import { agentId, attachmentName, beforeId, bodyError, ownerPeer, reactionEmoji } from './wire.ts';
import type { AgentRow, ChannelRow, DecisionRow, PostId, PostRow } from './wire.ts';

const status:Record<Phase,readonly [string,string?,string?]>={
  live:['Live'],reconnecting:['Reconnecting','Still reconnecting','Showing what you had. Your draft is kept.'],
  offline:['Offline',"You're offline",'Showing what you had. Your draft is kept.'],
  unreachable:["Can't reach","Can't reach your computer",'Is Tailscale on? Is the computer awake?'],
  'daemon-down':['atm stopped',"Your computer is up, but atm isn't running",'Start atm on the computer; this reconnects by itself.'],
  identity:['Not allowed',"This device isn't allowed","It's signed in to Tailscale as someone else."],
  origin:['Origin mismatch','Origin mismatch','Open atm from its Tailscale address.'],
};
const reactionNames=['Thumbs up','Check mark','Eyes','Cross mark'];
const palette=['#6cc5b6','#e79aa6','#8fb3ff','#c9c08f','#a9c9e8'];
const tint = (id:string) => id.endsWith('/chief') ? '#b7a4ff' : palette.at([...id].reduce((n,c)=>n+c.charCodeAt(0),0)%palette.length) ?? 'var(--paper)';
const initials = (id:string) => id==='owner' ? 'Y' :
  id.split('/').at(-1)?.match(/[a-z0-9]+/gi)?.slice(0,2).map(part=>part.charAt(0).toUpperCase()).join('') || '?';
const person = (id:string,channel?:ChannelRow) => id === 'owner' ? 'You' : id.startsWith(`${channel?.id}/`) ? id.split('/').at(-1) ?? id : id.replace('/',' ');
const label = (channel:ChannelRow) => channel.section==='system'&&channel.writable?'System':channel.kind === 'project' ? `#${channel.id}` : channel.members.map(m=>m.address).filter(a=>a!=='owner').map(a=>person(a)).join(' and ') || channel.id;
function contextPeer(c:ChannelRow,id=ownerPeer(c)) {
  return c.section!=='system'&&agentId(id)&&!c.former.includes(id)?id:undefined;
}
const clock = new Intl.DateTimeFormat(undefined,{hour:'2-digit',minute:'2-digit',hourCycle:'h23'});
function replyAge(at:string,now:number) {
  const minutes=Math.floor((now-Date.parse(at))/60_000);
  return minutes<1?'just now':minutes<60?`${minutes}m`:minutes<1440?`${Math.floor(minutes/60)}h`:`${Math.floor(minutes/1440)}d`;
}
const el = <K extends keyof HTMLElementTagNameMap>(tag:K,cls='',copy?:string) => {
  const node=document.createElement(tag); node.className=cls; if(copy!==undefined) node.textContent=copy; return node;
};
function get<T extends HTMLElement=HTMLElement>(id:string) {
  const node=document.getElementById(id);
  if (!node) throw new Error(`Missing chat shell element: ${id}`);
  return node as T;
}
const focusInPlace=(node?:HTMLElement|null)=>node?.focus({preventScroll:true});
const say = (node:Element,copy:string) => {if(node.textContent!==copy) node.textContent=copy;};
function button(copy:string,act:(b:HTMLButtonElement,e:PointerEvent)=>void,cls='') {
  const b=el('button',cls,copy); b.type='button'; b.addEventListener('click',e=>act(b,e)); return b;
}
const actionLabel=({option,pick}:DecisionAction)=>option===undefined?'Withdraw':pick===undefined?option:
  `${pick===option?'Keep':'Overrule:'} ${option}`;
function list<T>(box:HTMLElement,items:readonly T[],key:(t:T)=>string,make:(t:T)=>HTMLElement,signature:(t:T)=>string) {
  const old=new Map([...box.children].map(e=>[(e as HTMLElement).dataset.key,e as HTMLElement]));
  const keys=new Set<string|undefined>(items.map(key));
  // Drop obsolete siblings before ordering so unchanged rows don't get reinserted.
  for (const [id,node] of old) if(!keys.has(id)) node.remove();
  let next=box.firstElementChild;
  for (const item of items) {
    const id=key(item), sig=signature(item), prior=old.get(id);
    const row=prior?.dataset.signature===sig && prior ? prior : make(item);
    if (row!==prior) {row.dataset.key=id;row.dataset.signature=sig;if(prior===next) next=prior?.nextElementSibling ?? null;prior?.remove();}
    if (row!==next) box.insertBefore(row,next);
    next=row.nextElementSibling;old.delete(id);
  }
}
function outward(a:HTMLAnchorElement,href:string) {a.href=href;a.target='_blank';a.rel='noopener noreferrer';}
function appendBody(body:HTMLElement,tokens:readonly Markup[],prose:(into:HTMLElement,text:string)=>void) {
  for(const token of tokens) {
    if(typeof token==='string') {prose(body,token);continue;}
    const node=el(token.tag);
    if('text' in token) node.textContent=token.text;
    else appendBody(node,token.children,prose);
    if(token.tag==='table') {
      const scroll=el('div','md-table');scroll.tabIndex=0;scroll.append(node);body.append(scroll);continue;
    }
    if('align' in token) node.className=token.align;
    if(token.tag==='ol') node.setAttribute('start',String(token.start));
    if(token.tag==='a') outward(node as HTMLAnchorElement,token.href);
    if(token.tag==='pre') {
      node.tabIndex=0;
      if(token.lines) {
        const details=el('details'), more=`Show more · ${token.lines} lines`, summary=el('summary','',more);
        details.ontoggle=()=>say(summary,details.open?'Show less':more);
        details.append(summary,node);body.append(details);continue;
      }
    }
    body.append(node);
  }
}
function empty(box:HTMLElement,copy:string) {
  if(box.firstElementChild?.className!=='empty' || box.children.length!==1) box.replaceChildren(el('p','empty',copy));
  else say(box.firstElementChild,copy);
}

const dashboardStamp=(p:DashboardEntry)=>`${p.by} · Updated ${new Date(p.updated_at).toLocaleString()}`;
function dashboardPage(box:HTMLElement,page:DashboardEntry,channel:string,back:()=>void,desktop:MediaQueryList) {
  const panel=el('dialog','dashboard-page'), surface=el('div','dashboard-view');
  const bar=el('header','dashboard-bar'), caption=el('div','dashboard-caption');
  const stage=el('div','dashboard-stage'), frame=el('iframe'), loading=el('p','','Loading page…');
  const url=`/dashboard/pages/${page.id}?channel=${encodeURIComponent(channel)}`;
  let closing=false;
  const leave=()=>{if(!closing) {closing=true;back();}};
  const go=button('←',leave,'detail-pill dashboard-icon');go.ariaLabel=go.title='Back to Dashboard';
  // A dialog cannot itself enter fullscreen. Promote its surface without moving the frame.
  const full=()=>document.fullscreenElement===surface;
  const toggle=button('Full screen',()=>{
    void (full()?document.exitFullscreen():surface.requestFullscreen()).catch(()=>{if(!full()) toggle.hidden=true;});
  },'detail-pill');
  toggle.hidden=!document.fullscreenEnabled||typeof surface.requestFullscreen!=='function'||typeof document.exitFullscreen!=='function';
  surface.onfullscreenchange=()=>say(toggle,full()?'Exit full screen':'Full screen');
  const escape=(e:Event)=>{e.preventDefault();if(full()) toggle.click();else leave();};
  panel.oncancel=escape;
  panel.onkeydown=e=>{if(!panel.matches(':modal')&&e.key==='Escape'&&!e.repeat&&!e.defaultPrevented&&plainKey(e)) escape(e);};
  panel.ariaLabel=page.title;
  const when=new Date(page.updated_at).toLocaleString(undefined,{day:'numeric',month:'short',hour:'numeric',minute:'2-digit'});
  caption.append(el('strong','',page.title),el('small','',`${seatName(page.by)} · ${when}`));
  caption.title=`${page.title} · ${dashboardStamp(page)}`;
  bar.append(go,caption,button('Reload',load,'detail-pill'),toggle);
  loading.role='status';
  // Apply the empty sandbox before navigation, including when Reload reuses the frame.
  frame.setAttribute('sandbox','');frame.referrerPolicy='no-referrer';frame.title=page.title;
  frame.onload=()=>{loading.hidden=true;};
  function load() {
    loading.hidden=false;
    // Reload replaces the iframe's entry so Back still returns directly to the list.
    if(frame.contentWindow) frame.contentWindow.location.replace(url);else frame.src=url;
  }
  load();stage.append(frame,loading);surface.append(bar,stage);panel.append(surface);
  const events=new AbortController(), listen={signal:events.signal};
  const viewport=window.visualViewport;
  if(viewport) {
    // Follow a visual-only resize at normal scale, without reflowing pinch zoom.
    const resize=()=>{panel.style.maxHeight=viewport.scale===1?`${viewport.height}px`:'';};
    viewport.addEventListener('resize',resize,listen);resize();
  }
  let chatFocus:HTMLElement|undefined;
  document.addEventListener('focusin',e=>{
    if(desktop.matches) chatFocus=e.target instanceof HTMLElement&&e.target.closest('.channel')?e.target:undefined;
  },listen);
  const show=()=>desktop.matches?panel.show():panel.showModal();
  desktop.addEventListener('change',()=>{
    if(!panel.open) return;
    const active=document.activeElement, focus=desktop.matches&&chatFocus||active instanceof HTMLElement&&panel.contains(active)&&active;
    panel.close();show();
    if(focus) focusInPlace(focus);
  },listen);
  panel.onclose=()=>{if(!panel.open) events.abort();};
  box.append(panel);show();return panel;
}
function bindDashboard(box:HTMLElement,open:(id:string)=>void,back:()=>void,retire:()=>void,desktop:MediaQueryList) {
  let channel:string|undefined, selected:string|undefined, request:AbortController|undefined, pages:DashboardEntry[]|undefined;
  let panel:HTMLDialogElement|undefined, failed=false;
  const catalog=el('div','dashboard-list'), head=el('div','dashboard-list-head');
  const rows=el('div','dashboard-cards'), status=el('p','dashboard-note');
  const reload=button('Refresh',refresh,'detail-pill');reload.ariaLabel='Refresh dashboard';
  head.append(el('h3','','Published pages'),reload);status.role='status';catalog.append(head,status,rows);
  function paint() {
    reload.disabled=!!request;
    say(status,request?(pages?'Refreshing…':'Checking for pages…'):failed?'Dashboard unavailable.':pages?.length?'':'No pages published yet.');
    list(rows,pages??[],p=>p.id,p=>{
      const card=button('',()=>open(p.id),'file-chip');card.setAttribute('aria-label',p.title);
      card.append(el('strong','',p.title),el('small','',dashboardStamp(p)));
      for(const row of p.preview??[]) {
        card.append(el('span',row.tone,row.label+(row.percent===undefined?'':` · ${row.percent}%`)));
      }
      return card;
    },p=>JSON.stringify(p));
    const page=pages?.find(p=>p.id===selected);
    if(page&&channel&&!panel) panel=dashboardPage(box,page,channel,back,desktop);
  }
  function closePage() {panel?.close();panel?.remove();panel=undefined;}
  function refresh() {
    if(!channel||request) return;
    const pending=new AbortController();request=pending;paint();
    void readDashboard(channel,pending.signal).catch(()=>undefined).then(next=>{
      if(request===pending) {
        failed=!next;pages=next??pages;request=undefined;paint();
        if(next&&selected&&!next.some(p=>p.id===selected)) retire();
      }
    });
  }
  return (scope?:string,id?:string)=>{
    if(scope!==channel) {
      closePage();request?.abort();request=pages=undefined;failed=false;channel=scope;selected=id;
      if(scope) {box.replaceChildren(catalog);refresh();} else box.replaceChildren();
    } else if(scope&&id!==selected) {
      const prev=selected;selected=id;closePage();paint();
      if(prev&&!id) (rows.querySelector<HTMLElement>(`[data-key="${CSS.escape(prev)}"]`)??reload).focus();
    }
  };
}

// Only the painted image participates. The stage, chrome and surrounding page
// keep native gesture handling. Rebase whenever the active contact pair changes.
function bindPhoto(stage:HTMLElement,img:HTMLImageElement,viewer:HTMLDialogElement) {
  const points=new Map<number,Contact>(), center={x:0,y:0,d:1}, fit={x:0,y:0,scale:1};
  let frame=fit, base=fit, start=center, tap=false, multiTouch=false;
  // Count all live fingers on each start, not just the sampled image pair.
  // Lifting the other fingers must not turn the rest of a gesture into a tap.
  const touchStart=(e:TouchEvent)=>{multiTouch=e.touches.length>1;};
  viewer.addEventListener('touchstart',touchStart,{capture:true,passive:true});
  const point=(e:PointerEvent)=>{
    const box=stage.getBoundingClientRect();return {x:e.clientX-box.x-box.width/2,y:e.clientY-box.y-box.height/2,d:1};
  };
  function sample() {
    const [a,b]=points.values();return !a?center:!b?a:{x:(a.x+b.x)/2,y:(a.y+b.y)/2,d:Math.hypot(a.x-b.x,a.y-b.y)};
  }
  const rebase=()=>{base=frame;start=sample();};
  function apply(from:typeof fit,a:Contact,b:Contact) {
    const box=img.getBoundingClientRect();
    frame=zoom(from,a,b,box.width/frame.scale,box.height/frame.scale,stage.clientWidth,stage.clientHeight);
    img.style.transform=`translate(${frame.x}px,${frame.y}px) scale(${frame.scale})`;
  }
  function cancel() {
    for(const id of points.keys()) if(img.hasPointerCapture(id)) img.releasePointerCapture(id);
    points.clear();tap=false;
  }
  function reset() {cancel();frame=fit;img.style.transform='';}
  img.onpointerdown=e=>{
    if(points.size===2||e.button!==0) return;
    points.set(e.pointerId,point(e));img.setPointerCapture(e.pointerId);tap=points.size===1;rebase();
  };
  img.onpointermove=e=>{
    if(!points.has(e.pointerId)) return;
    points.set(e.pointerId,point(e));const end=sample();
    if(tap&&Math.hypot(end.x-start.x,end.y-start.y)<=4) return;
    tap=false;apply(base,start,end);
  };
  img.onpointerup=e=>{
    if(!points.delete(e.pointerId)) return;
    if(tap&&frame.scale>1&&(e.pointerType!=='touch'||!multiTouch)) apply(frame,point(e),center);
    tap=false;rebase();
  };
  img.onpointercancel=img.onlostpointercapture=e=>{if(points.has(e.pointerId)) cancel();};
  for(const [id,d] of [['zoom-in',2],['zoom-out',0.5]] as const) get(id).onclick=()=>{cancel();apply(frame,center,{...center,d});};
  const pans:Record<string,[number,number]>={ArrowLeft:[40,0],ArrowRight:[-40,0],ArrowUp:[0,40],ArrowDown:[0,-40]};
  stage.onkeydown=e=>{
    const delta=pans[e.key];
    if(delta&&plainKey(e)&&frame.scale>1) {e.preventDefault();cancel();apply(frame,center,{x:delta[0],y:delta[1],d:1});}
  };
  const observer=new ResizeObserver(reset);observer.observe(stage);
  return {reset,dispose:()=>{observer.disconnect();viewer.removeEventListener('touchstart',touchStart,true);}};
}

export const phoneRail=matchMedia('(max-width: 599px) and (pointer: coarse)');

export function mount(app:HTMLElement,emit:(u:UiInput|{type:'back'})=>void,saved:unknown,blob:(id:string)=>Blob|undefined,
  fileHead:SessionIO['fileHead'], directory:()=>Promise<AgentRow[]|undefined>, historyNav:{openPhoto():void;backPhoto():boolean;retirePage():boolean},previews:Previews) {
  const side=get('side-log'), channelLog=get('channel-log'), threadLog=get('thread-log'), detailsLog=get('details-log');
  const detailsTitle=get('details-title'), detailsOpen=get<HTMLButtonElement>('open-details'), moreFiles=get<HTMLButtonElement>('details-older');
  const fileBox=get('details-files'), photoBox=get('details-photos'), docBox=get('details-documents'), infoBox=get('details-info');
  const desktop=matchMedia('(min-width: 1100px)');
  const showDashboard=bindDashboard(infoBox,page=>emit({type:'details',detail:{tab:'dashboard',page}}),()=>emit({type:'back'}),()=>historyNav.retirePage(),desktop);
  const tabButtons=new Map(detailsTabs.map(tab=>[tab,button(tab.charAt(0).toUpperCase()+tab.slice(1),
    ()=>emit({type:'details',detail:{tab},replace:true}),'detail-pill')]));
  get('details-tabs').append(...tabButtons.values());
  const stepBack=()=>emit({type:'back'});
  detailsOpen.onclick=()=>s.detail?stepBack():emit({type:'details',detail:{tab:'files'}});
  const checks=new WeakMap<HTMLElement,()=>Promise<void>>(), thumbnails=new Map<HTMLElement,()=>void>();
  let checking=0, fileLimit=24, unrevealed=false, mounted=true;
  moreFiles.onclick=()=>{if(unrevealed) {fileLimit+=24;render(s,entry);} else emit({type:'older'});};
  const pull=bindPull(side,channelLog,source=>emit({type:'refresh',source}));
  const nav=get('channels'), settingsOpen=get('open-settings'), settingsBack=get('settings-back');
  const newMessage=get('open-picker'), picker=get<HTMLDialogElement>('picker'), search=get<HTMLInputElement>('picker-search');
  const matches=get('picker-results'), pickerNote=get('picker-note'), unavailable=get('picker-offline');
  let people:AgentRow[]=[], options:HTMLButtonElement[]=[], highlighted=0, lookup=0, opener:HTMLElement|undefined;
  function activateChat(e:PointerEvent,channel:string,recipient?:string) {
    // A touch click can arrive even when the primary pointer is fine.
    emit({type:'select',channel,recipient,activation:e.pointerType==='touch'?'touch':'chat'});
  }
  let wantsContext=false;
  function contextDemand() {
    const wanted=[nav,channelTitle,infoBox,matches].some(node=>node.getClientRects().length&&
      [...node.querySelectorAll('.meter')].some(meter=>meter.getClientRects().length));
    if(wanted===wantsContext) return;
    wantsContext=wanted;
    queueMicrotask(()=>{if(mounted) emit({type:'context-demand',wanted:wantsContext});});
  }
  function paintContext(node:HTMLElement) {
    const pct=Math.floor(s.context?.get(node.dataset.agent??'')??-1);
    node.dataset.band=pct<0?'unknown':pct<50?'low':pct<80?'mid':'high';
    node.querySelector('circle+circle')?.setAttribute('stroke-dasharray',`${Math.max(0,pct)} 100`);
    const note=node.lastElementChild;
    if(note) say(note,pct<0?'Context unavailable':`${pct}% context used`);
  }
  const meter=get<HTMLTemplateElement>('context-meter').content;
  function contextName(name:string,id?:string,visible=false) {
    if(!id) return name;
    const node=meter.firstElementChild!.cloneNode(true) as HTMLElement;node.dataset.agent=id;
    node.firstElementChild!.textContent=name;node.lastElementChild!.className=visible?'ro':'sr-only';
    paintContext(node);return node;
  }
  function closePicker(restore=true) {
    lookup++;picker.close();people=[];options=[];matches.replaceChildren();contextDemand();
    if(restore) {
      const target=[opener,newMessage].find(node=>node?.checkVisibility({visibilityProperty:true})&&!node.closest('[inert],:disabled'));
      focusInPlace(target);readSoon();
    }
    opener=undefined;
  }
  function highlight(scroll=false) {
    for(const [i,item] of options.entries()) item.setAttribute('aria-selected',String(i===highlighted));
    const selected=options.at(highlighted);
    if(selected) {search.setAttribute('aria-activedescendant',selected.id);if(scroll) selected.scrollIntoView({block:'nearest'});}
    else search.removeAttribute('aria-activedescendant');
  }
  function paintPicker(reset=false) {
    const prior=reset?undefined:options.at(highlighted)?.dataset.channel, found=pickerResults(s.channels,people,search.value,hiddenIds), projects=new Map<string,HTMLElement>();
    matches.replaceChildren();for(const [i,r] of found.slice(0,40).entries()) {
      let group=projects.get(r.project);
      if(!group) {
        const title=seatName(r.project);group=el('div');group.setAttribute('role','group');group.setAttribute('aria-label',title);
        group.append(el('h3','sect',title));projects.set(r.project,group);matches.append(group);
      }
      const item=button('',(_,e)=>{closePicker(false);activateChat(e,r.channel,r.recipient);},'item');
      item.tabIndex=-1;item.id=`picker-option-${i}`;item.dataset.channel=r.channel;item.setAttribute('role','option');
      const name=el('span','item-name'), row=conversation(r.channel);
      name.append(contextName(r.name,r.recipient??(row&&contextPeer(row))),r.state?` · ${seatName(r.state)}`:'',el('small','',r.address));
      item.append(name,el('small','ro',r.action));group.append(item);
    }
    options=Array.from(matches.querySelectorAll('button'));
    say(pickerNote,found.length>40?'Refine search to see more matches.':found.length?'':search.value.trim()?
      `No matches for “${search.value.trim()}”. Try a project or full address.`:'Search by agent, project or conversation.');
    pickerNote.hidden=!pickerNote.textContent;
    highlighted=Math.max(0,options.findIndex(b=>b.dataset.channel===prior));highlight();contextDemand();
  }
  async function loadPicker() {
    const id=++lookup;people=[];unavailable.hidden=true;paintPicker();
    const rows=await directory();if(!picker.open||lookup!==id) return;
    people=rows??[];unavailable.hidden=!!rows;paintPicker();
  }
  function openPicker(from?:HTMLElement) {
    if(picker.open) {search.focus();return true;}
    if(s.phase==='identity'||s.phase==='origin'||document.querySelector('dialog:modal')) return false;
    opener=from;search.value='';picker.showModal();search.focus();void loadPicker();return true;
  }
  newMessage.onclick=()=>openPicker(newMessage);
  get('picker-cancel').onclick=()=>closePicker();get('picker-retry').onclick=()=>{search.focus();void loadPicker();};
  picker.oncancel=e=>{e.preventDefault();closePicker();};
  search.oninput=()=>paintPicker(true);
  search.onkeydown=e=>{
    if(!plainKey(e)||!options.length||!['ArrowUp','ArrowDown','Enter'].includes(e.key)) return;
    e.preventDefault();
    if(e.key==='Enter') {if(!e.repeat) options.at(highlighted)?.click();}
    else {highlighted=(highlighted+options.length+(e.key==='ArrowUp'?-1:1))%options.length;highlight(true);}
  };
  settingsOpen.querySelector('.avatar')?.append(initials('owner'));
  settingsOpen.addEventListener('click',()=>emit({type:'settings'}));
  const channelTitle=get('channel-title'), dialog=get<HTMLDialogElement>('decision-confirm');
  const accept=get('decision-accept'), reasonField=get('decision-reason'), input=get<HTMLInputElement>('decision-input');
  const modalTitle=get('decision-title'), modalCopy=get('decision-copy');
  const viewer=get<HTMLDialogElement>('photo-view'), full=get<HTMLImageElement>('full-photo');
  const report=get('file-text'), markdown=get('file-markdown'), fallback=get<HTMLAnchorElement>('file-download');
  const fileTitle=get('file-title'), photo=bindPhoto(get('photo-stage'),full,viewer), close=viewer.querySelector('button')!;
  let photoOrigin:HTMLElement|undefined;
  function hidePhoto() {
    if(!photoOrigin) return;
    const target=photoOrigin.isConnected?photoOrigin:s.detail?tabButtons.get(s.detail.tab):s.pane==='thread'?threadTitle:channelTitle;
    viewer.close();clearViewer();focusInPlace(target);
  }
  function photoBack(e:Event) {if(photoOrigin) {e.preventDefault();if(!historyNav.backPhoto()) hidePhoto();}}
  viewer.oncancel=viewer.onsubmit=photoBack;
  let readingFile:AbortController|undefined, fileOrigin:HTMLElement|undefined;
  function clearViewer() {
    if(photoOrigin) {photo.reset();photoOrigin=undefined;viewer.classList.remove('photo');viewer.ariaLabel='Attachment';close.removeAttribute('aria-label');say(close,'Close');full.alt='';}
    readingFile?.abort();readingFile=fileOrigin=undefined;
    full.hidden=report.hidden=markdown.hidden=fallback.hidden=fileTitle.hidden=true;
    viewer.classList.remove('md-view');fileTitle.textContent='';
    full.removeAttribute('src');report.textContent='';markdown.replaceChildren();fallback.removeAttribute('href');
  }
  viewer.onclose=()=>{if(!viewer.open)clearViewer();};
  function showFile(name:string,md=false) {
    viewer.setAttribute('aria-label',name);
    if(md) {viewer.classList.add('md-view');say(fileTitle,name);fileTitle.hidden=false;}
    if(!viewer.open) viewer.showModal();
  }
  function download(link:HTMLAnchorElement,url:string,name:string) {
    link.href=url;link.download=name;return link;
  }
  function showPhoto(name:string,url:string,origin:HTMLElement) {
    clearViewer();photoOrigin=origin;if(origin.closest('#details')) fileOrigin=origin;
    historyNav.openPhoto();viewer.classList.add('photo');say(close,'←');close.ariaLabel=`Back to ${fileOrigin?'Files':origin.closest('#replies')?'thread':'conversation'}`;
    full.src=url;full.alt=name;full.hidden=false;showFile(name);
  }
  function attachment(path:string,detail?:DetailFile) {
    const name=attachmentName(path)??'file', photo=isPhoto(name), absolute=path.startsWith('/');
    if(!detail&&!absolute) return el('span','file-chip',name);
    const url=fileUrl(path), chip=()=>{
      const copy=(size?:number,hint?:string)=>detail?
        [fileDetails(name,size,true),person(detail.author,channel),clock.format(Date.parse(detail.postedAt)),hint].filter(Boolean).join(' · '):
        hint??fileDetails(name,size);
      const nameLabel=detail?el('span','detail-name',name):name;
      const open=button(detail?'':name,()=>{
        if(photo&&detail) return showPhoto(name,url,open);
        clearViewer();const request=readingFile=new AbortController(), md=/\.md$/i.test(name);
        if(detail) fileOrigin=open;
        report.hidden=false;say(report,'Opening…');showFile(name,md);
        const current=()=>readingFile===request&&viewer.open;
        void fileText(path,request.signal).then(text=>{
          if(!current()) return;
          if(!md) {say(report,text);return;}
          appendBody(markdown,parseMessage(text,true),(node,prose)=>node.append(prose));
          report.hidden=true;markdown.hidden=false;
        },()=>{
          if(!current()) return;
          say(report,"Couldn't preview this file.");download(fallback,url,name).hidden=false;
        });
      },'file-chip'), info=el('small','',copy(undefined,!absolute?'On the computer only':detail&&s.phase!=='live'?'Connect to open':undefined));
      open.disabled=true;if(detail) {open.dataset.scrollId=detail.key;open.append(nameLabel);}open.append(info);
      const check=()=>fileHead(path).then(({size,text,unavailable})=>{
        if(detail&&(!mounted||!open.isConnected||s.phase!=='live')) return;
        say(info,copy(size,unavailable??(size===undefined?"Couldn't check this file.":undefined)));
        if(unavailable) return;
        if(text||detail&&photo) open.disabled=false;
        else {
          const link=download(el('a','file-chip'),url,name);link.append(nameLabel,info);
          Object.assign(link.dataset,open.dataset);open.replaceWith(link);
        }
        if(detail&&photo&&size!==undefined&&size<=1024*1024) return new Promise<void>(done=>{
          // The scheduler has already admitted a visible row; don't defer the GET again.
          const image=el('img');image.alt='';
          const finish=(keep:boolean)=>{
            clearTimeout(timer);thumbnails.delete(open);image.onload=image.onerror=null;
            if(!keep) {image.src='';image.remove();}
            done();
          };
          const cancel=()=>finish(false), timer=setTimeout(cancel,15_000);
          thumbnails.set(open,cancel);image.onload=()=>finish(true);image.onerror=cancel;
          image.src=url+'&thumb=1';open.append(image);
        });
      });
      if(!detail) void check(); else if(absolute&&s.phase==='live') checks.set(open,check);
      return open;
    };
    if(detail||!photo) return chip();
    const image=el('img'), thumb=button('',()=>showPhoto(name,image.src,thumb),'thumbnail');
    thumb.disabled=true;image.onload=()=>{thumb.disabled=false;};
    image.loading='lazy';image.alt=name;image.onerror=()=>thumb.replaceWith(chip());
    image.src=url+'&thumb=1';thumb.append(image);
    return thumb;
  }
  const threadTitle=get('thread-title');
  const postBox=get('posts'), replies=get('replies'), older=get<HTMLButtonElement>('older');
  const recovery=get('recovery'), recoveryTitle=recovery.querySelector('summary')!, recoveryRows=recovery.querySelector('div')!;
  const back=get<HTMLButtonElement>('thread-back'), bars=[...app.querySelectorAll('.conn')];
  const connLabel=get('connection-label'), banner=get('connection-banner');
  const bannerHead=banner.querySelector('strong'), bannerSub=banner.querySelector('small');
  const bookmarks=Array.isArray(saved)?saved:[];
  const sidePos=preserveScroll(side,false,bookmarks.at(0)), channelPos=preserveScroll(channelLog,true,bookmarks.at(1));
  const threadPos=preserveScroll(threadLog,true,bookmarks.at(2)), detailsPos=preserveScroll(detailsLog,false,bookmarks.at(3));
  const positions=[sidePos,channelPos,threadPos,detailsPos];
  let s:ChatState, focused:number|undefined, channel:ChannelRow|undefined, reading=0, busy=false;
  const findPost=(id:string,thread:boolean)=>(thread?replies:postBox).querySelector<HTMLElement>(`[data-post-id="${id}"]`);
  type ConfirmOrigin=HTMLButtonElement|(()=>void);
  let entry:number|undefined, confirmation:{from:ConfirmOrigin;action?:DecisionAction}|undefined;
  function dismiss() {
    const from=confirmation?.from;if(!from) return;confirmation=undefined;
    dialog.close();input.value=modalTitle.textContent=modalCopy.textContent='';accept.onclick=null;
    if(typeof from==='function') {from();return;}
    const root=from.closest<HTMLElement>('.msg');
    const heading=s.pane==='thread'&&root?.classList.contains('thread-root')?threadTitle:channelTitle;
    focusInPlace(from.isConnected&&!from.disabled?from:root?.isConnected?root:heading);
  }
  get('decision-cancel').onclick=dismiss;
  dialog.oncancel=e=>{e.preventDefault();dismiss();};
  function confirm(from:ConfirmOrigin,title:string,copy:string,yes:string,commit:(reason?:string)=>void,
    action?:DecisionAction,retry=false) {
    confirmation={from,action};
    say(modalTitle,title);say(modalCopy,copy);say(accept,yes);
    reasonField.hidden=!action||action.option!==undefined;input.value=action?.reason??'';
    input.readOnly=retry;
    accept.onclick=()=>{
      const reason=input.value.trim()||undefined;
      input.setCustomValidity(reason&&new TextEncoder().encode(reason).length>8192?'Reason is over 8 KiB.':'');
      if(!input.reportValidity()) return;
      commit(reason);dismiss();
    };
    dialog.showModal();
  }
  const sheet=get<HTMLDialogElement>('message-actions'), panel=sheet.querySelector('div')!, clipboardStatus=panel.querySelector('small')!;
  const rowOpeners=new WeakMap<HTMLElement,()=>boolean>();
  const railRow=(target:Element)=>target.closest<HTMLElement>('#channels [data-section-row]');
  const findRow=(id:string,selector='[data-section-row]')=>nav.querySelector<HTMLElement>(`${selector}[data-channel="${CSS.escape(id)}"]`);
  let openRowActions='';
  function replacementRow(row:HTMLElement) {
    const next=findRow(row.dataset.channel??'');
    return next&&JSON.stringify(rowActions(next))===openRowActions?next:null;
  }
  let custom:ReturnType<typeof projectSections>['custom']=[];
  const redraw=()=>{if(s) render(s,entry);};
  const sections=createSections(fetch,redraw), archive=createArchive(fetch,redraw);
  let hiddenIds:readonly string[]=[];
  const fold=get<HTMLDetailsElement>('archived'), summary=fold.querySelector('summary')!, badge=summary.lastElementChild as HTMLElement;
  const archivedBody=get('archived-rows'), missing=get('archived-missing'), toast=get('archive-toast');
  fold.ontoggle=()=>{if(fold.open) void archive.refresh();contextDemand();};
  function restore(id:string,revision=archive.snapshot().layout?.revision) {if(revision!==undefined) void changeArchive(id,revision,false);}
  const headerRestore=[channelTitle,threadTitle].map(title=>{
    const b=button('Archived · Restore',()=>{if(channel) restore(channel.id);});title.after(b);return b;
  });
  async function changeArchive(id:string,revision:number,hide:boolean) {
    const visible=hide?[...nav.querySelectorAll<HTMLElement>('[data-section-row]')].filter(b=>b.checkVisibility()):[];
    const at=visible.findIndex(b=>b.dataset.channel===id);
    const changed=await archive.commit(revision,id);
    if(!mounted) return;
    const {layout,message}=archive.snapshot();
    if(changed===undefined&&!hide&&channel?.id===id&&!nav.checkVisibility()) say(toast,message);
    if(layout?.archived.includes(id)!==hide) return;
    toast.replaceChildren();
    if(hide&&changed!==undefined) toast.append('Conversation archived ',button('Undo',()=>restore(id,changed)));
    if(document.activeElement!==document.body) return;
    if(!nav.checkVisibility()) return focusInPlace(s.pane==='thread'?threadTitle:channelTitle);
    const back=hide?visible.slice(at+1).map(b=>findRow(b.dataset.channel!)).find(b=>b?.checkVisibility()):findRow(id), group=back?.closest('section,details');
    (back?.checkVisibility()?back:group?.querySelector<HTMLElement>('.sect')??summary).focus();
  }
  const sectionNote=get('section-note'), chatsHeading=el('h2','sect','Chats');
  const addSection=button('+ New section',()=>menu.open({},custom),'item');
  function focusSection({channel,id,trigger}:{channel?:string;id?:string;trigger?:HTMLElement}) {
    const row=channel?findRow(channel):undefined;
    const option=id?nav.querySelector<HTMLElement>(`[data-user-section="${CSS.escape(id)}"] .section-options`):undefined;
    const target=[trigger,row,row?.closest('[data-user-section]')?.querySelector<HTMLElement>('.sect'),option,addSection,newMessage]
      .find(b=>b?.checkVisibility()&&!(b instanceof HTMLButtonElement&&b.disabled));
    focusInPlace(target);
  }
  const menu=sectionMenu(app,sections,el,button,focusSection,id=>!!findRow(id),readSoon);
  const conversation=(id?:string)=>s.channels.find(c=>c.id===id);
  function rowActions(row:HTMLElement) {
    const {ready,layout}=archive.snapshot(),listed=conversation(row.dataset.channel);
    return {revision:ready&&listed&&listed.section!=='system'?layout?.revision:undefined,moves:menu.moves(custom,row)};
  }
  function moveRow(row:HTMLElement,trigger?:HTMLElement) {
    const id=row.dataset.channel;if(!id||!row.checkVisibility()) return false;
    const actions=rowActions(row),{revision}=actions;
    if(!menu.open({channel:id,trigger},custom,row,revision===undefined?undefined:()=>{void changeArchive(id,revision,true);},actions.moves)) return false;
    openRowActions=JSON.stringify(actions);return true;
  }
  const press=bindPostPress(app,row=>railRow(row)?moveRow(row):rowOpeners.get(row)?.()??false,window,{
    rowAt:target=>railRow(target)??(phoneRail.matches?target.closest<HTMLElement>('#channels .section-head>.sect'):null),
    port:side,captureTarget:nav,
    prepare(row) {
      if(!phoneRail.matches||!side.contains(row)) return;
      const id=row.closest<HTMLElement>('[data-user-section]')?.dataset.userSection;
      const key=row.dataset.channel, listed=conversation(key), modal=()=>app.querySelector('dialog[open]');
      const {layout,ready}=sections.snapshot(), draggable=ready&&layout&&row.dataset.sectionRow!=='archive-only';
      return {valid(){
        const current=sections.snapshot();
        return phoneRail.matches&&row.checkVisibility()&&!modal()&&(draggable?current.ready&&current.layout===layout:
          !!listed&&listed.section!=='system'&&archive.snapshot().ready);
      },lift(point){
        const drag=draggable?beginSidebarDrag(side,nav,row,listed?label(listed):row.textContent,point):undefined;
        const origin={channel:key,id,trigger:row};pull.cancel();
        return {move:drag?.move,cancel:()=>drag?.clear(),end(at,dragged){
          const edit=dragged?drag?.drop(at):undefined;drag?.clear();
          if(!dragged) {if(key) moveRow(row);else menu.open(origin,custom);}
          else if(edit&&layout&&editSections(layout,edit)) void sections.commit(layout.revision,edit).then(()=>{
            if(mounted&&side.clientHeight&&document.activeElement===document.body&&!modal()) focusSection(origin);
          });
        }};
      }};
    },
  });
  phoneRail.addEventListener('change',redraw);
  nav.onkeydown=e=>{
    if(e.defaultPrevented||e.isComposing||e.repeat||!(e.target instanceof Element)||!(e.key==='ContextMenu'||e.shiftKey&&e.key==='F10')) return;
    const row=railRow(e.target);if(row&&moveRow(row)) e.preventDefault();
  };
  const sheetActions=actionSheet(sheet,panel,()=>closeActions());
  let opened:{row:HTMLElement;trigger:HTMLButtonElement;restore:()=>void;fromBrowse:boolean}|undefined;
  function closeActions(restore=true) {
    const target=opened;if(!target) return;
    opened=undefined;sheetActions.clear();sheet.close();panel.replaceChildren();target.trigger.setAttribute('aria-expanded','false');
    if(restore) target.restore();
  }
  sheet.oncancel=e=>{e.preventDefault();closeActions();};
  function actionTrigger(row:HTMLElement,body:string,find:()=>HTMLElement|null,controls:(restore:()=>void,copy:HTMLButtonElement)=>HTMLElement[]) {
    const trigger=button('Message actions',b=>show(b),'message-trigger');
    trigger.setAttribute('aria-haspopup','dialog');trigger.setAttribute('aria-expanded','false');
    trigger.setAttribute('aria-controls',sheet.id);
    function show(from:HTMLElement) {
      if(sheet.open||dialog.open||viewer.open||!row.isConnected||!row.getClientRects().length) return false;
      const origin=from===browsing?row.closest<HTMLElement>('.log'):null;
      const key=origin&&browseScope(origin), input=browseInput;
      const restore=()=>{
        if(origin&&key!==browseScope(origin)) return;
        const current=find();if(origin&&fine.matches) {if(origin.checkVisibility()) browse(origin,current,true,input);else foldBrowse();return;}
        const target=from===trigger?current?.querySelector<HTMLElement>('.message-trigger'):current;
        const heading=s.pane==='thread'?threadTitle:s.pane==='home'?settingsOpen:channelTitle;
        focusInPlace(target?.getClientRects().length?target:heading);
      };
      const invocation=opened={row,trigger,restore,fromBrowse:!!origin};
      let copying=false;
      trigger.setAttribute('aria-expanded','true');say(clipboardStatus,'');
      const copy=choice(button('Copy text',async()=>{
        if(copying||opened!==invocation) return;
        copying=true;say(clipboardStatus,'');
        try {await navigator.clipboard.writeText(body);}
        catch {copying=false;if(opened===invocation) say(clipboardStatus,"Couldn't copy text.");return;}
        if(opened===invocation) closeActions();
      }),'copy');sheetActions.show(row,...controls(restore,copy),clipboardStatus);return true;
    }
    row.onkeydown=e=>{
      if(e.target===trigger&&e.repeat&&e.key==='Enter') {e.preventDefault();return;}
      if(e.target!==browsing&&e.shiftKey&&e.key==='F10'&&(e.target===row||e.target===trigger)&&show(e.target===trigger?trigger:row)) e.preventDefault();
    };
    rowOpeners.set(row,()=>show(row));return trigger;
  }
  function backLabel(){back.textContent=desktop.matches?'×':'‹';back.setAttribute('aria-label',desktop.matches?'Close thread':'Back');}
  function layout(){backLabel();if(s?.detail) render(s,entry);}
  desktop.addEventListener('change',layout);addEventListener('resize',contextDemand);backLabel();
  for(const b of [get('home-back'),back,settingsBack,get('details-back')]) b.onclick=stepBack;
  older.addEventListener('click',()=>emit({type:'older'}));
  const logs=[channelLog,threadLog,detailsLog], divider=el('div','new-line','New');
  const port=()=>s.pane==='thread'?threadLog:channelLog;
  const jumpNew=button('Jump to new',()=>{
    divider.scrollIntoView({block:'start'});
    focusInPlace(divider.nextElementSibling as HTMLElement|null);
  },'older jump-new');
  const latest=button('Latest reply',()=>{
    if(s.pane!=='thread'||!threadLog.clientHeight) return;
    threadLog.scrollTop=threadLog.scrollHeight;
    (replies.lastElementChild as HTMLElement|null)?.focus({preventScroll:true});
  },'older jump-new');
  latest.hidden=true;threadLog.previousElementSibling?.append(latest);
  let refont=false, reachedNew=false;
  const visible=(log:HTMLElement)=>log.checkVisibility({visibilityProperty:true,opacityProperty:true});
  function readSoon() {
    if(reading||!mounted) return;
    reading=requestAnimationFrame(()=>{
      reading=0;
      channelForm.fit(refont);threadForm.fit(refont);refont=false;
      if(divider.isConnected&&!reachedNew&&document.visibilityState==='visible'&&visible(port())) {
        const line=divider.getBoundingClientRect(), box=port().getBoundingClientRect();
        reachedNew=!!line.height&&line.top<box.bottom&&line.bottom>box.top;
      }
      jumpNew.hidden=!divider.isConnected||reachedNew;
      latest.hidden=s.pane!=='thread'||!threadLog.clientHeight||threadPos.atBottom()||!replies.lastElementChild?.matches('.msg:not(.thread-root)');
      if (s.phase!=='live'||!s.channel||picker.open||menu.shown||document.visibilityState!=='visible') return;
      if(mounted&&s.detail?.tab==='files'&&checking<2) {
        const {top,bottom}=detailsLog.getBoundingClientRect();
        for(const row of fileBox.querySelectorAll<HTMLElement>('[data-scroll-id]')) {
          const check=checks.get(row), rect=row.getBoundingClientRect();
          if(!check||rect.bottom<=top||rect.top>=bottom) continue;
          checks.delete(row);checking++;void check().finally(()=>{checking--;if(mounted) readSoon();});
          if(checking===2) break;
        }
      }
      let through:PostId|undefined;
      for(const log of logs) {
        if(log===detailsLog||!visible(log)) continue;
        const box=log.getBoundingClientRect();
        for(const end of log.querySelectorAll<HTMLElement>('[data-end]')) {
          const pos=end.getBoundingClientRect(), id=end.dataset.end as PostId|undefined;
          if(id&&pos.height&&pos.top>=box.top&&pos.bottom<=box.bottom&&(!through||beforeId(through,id))) through=id;
        }
      }
      if(through) emit({type:'visible',channel:s.channel,through});
    });
  }
  const reader=new ResizeObserver(()=>{
    if(browsing&&!browsing.checkVisibility()) foldBrowse();
    if(opened&&!opened.row.getClientRects().length) closeActions();
    readSoon();
  });
  document.addEventListener('fullscreenchange',readSoon);
  for(const log of logs) log.addEventListener('scroll',readSoon,{passive:true});
  for(const box of [...logs,postBox,replies]) reader.observe(box);
  const coarse=matchMedia('(any-pointer: coarse)'), fine=matchMedia('(pointer:fine)');
  let browsing:HTMLElement|undefined, browseInput:HTMLTextAreaElement|undefined;
  const browsePosts=new WeakMap<HTMLElement,PostRow>();
  const browseEvents=new AbortController(), listen={signal:browseEvents.signal};
  const browseScope=(log:HTMLElement)=>scopeKey(s.channel??'',log===threadLog?s.thread:undefined);
  const browseBlocked=()=>!fine.matches||!getSelection()?.isCollapsed||editing||!s.channel||
    s.phase==='identity'||s.phase==='origin'||channelForm.popup()||threadForm.popup()||app.querySelector('dialog:modal');
  function exitBrowse(log:HTMLElement,e:KeyboardEvent) {
    const input=browseInput;
    const target=input?.checkVisibility({visibilityProperty:true})&&!input.readOnly&&!input.disabled?input:e.key==='Escape'?log:null;
    if(target) {focusInPlace(target);e.preventDefault();}
  }
  function foldBrowse(){
    clearBrowse();if(s.pane==='home') {focusInPlace(settingsOpen);return;}
    const heading=s.detail?detailsTitle:s.pane==='thread'?threadTitle:channelTitle;
    heading.tabIndex=-1;focusInPlace(heading);
  }
  function clearBrowse(){browsing?.removeAttribute('aria-describedby');browsing=undefined;browseInput=undefined;}
  function browse(log:HTMLElement,row:HTMLElement|null,keepReveal=false,input=browseInput) {
    clearBrowse();if(!row) {focusInPlace(log);return;}
    row.setAttribute('aria-describedby',log.id+'-move');focusInPlace(row);browsing=row;browseInput=input;
    const box=log.getBoundingClientRect(), rect=row.getBoundingClientRect(), above=rect.top-box.top, below=rect.bottom-box.bottom;
    if(above<0&&below<0) log.scrollTop+=Math.max(above,below);
    if(above>0&&below>0) log.scrollTop+=Math.min(above,below);
    if(keepReveal) (log===threadLog?threadPos:channelPos).saveCurrent();
  }
  const browseRows=(log:HTMLElement)=>[...log.querySelectorAll<HTMLElement>('article.msg[data-post-id]')].filter(r=>r.checkVisibility());
  function startBrowse(log:HTMLElement,input?:HTMLTextAreaElement) {
    const box=log.getBoundingClientRect();let best=Infinity,next:HTMLElement|undefined;
    for(const row of browseRows(log)) {
      const rect=row.getBoundingClientRect(), gap=Math.max(box.top-rect.bottom,rect.top-box.bottom);
      const distance=gap<0?-1:gap;if(distance<=best) {best=distance;next=row;}
    }
    if(next) browse(log,next,true,input);return !!next;
  }
  for(const log of [channelLog,threadLog]) {
    const hint=el('small','browse-log','Enter to browse messages'), move=el('small','browse-row','↑ ↓ move · E edit · Enter actions · Esc back');
    hint.id=log.id+'-enter';move.id=log.id+'-move';log.after(hint,move);
    function hintMode(){if(fine.matches) log.setAttribute('aria-describedby',hint.id);else {log.removeAttribute('aria-describedby');clearBrowse();}}
    fine.addEventListener('change',hintMode,listen);hintMode();
    browseEvents.signal.addEventListener('abort',()=>{hint.remove();move.remove();log.removeAttribute('aria-describedby');});
    log.addEventListener('focusout',e=>{if(e.target===browsing) {
      if(!e.relatedTarget&&!log.checkVisibility()) foldBrowse();else clearBrowse();
    }},listen);
    log.addEventListener('pointerdown',clearBrowse,listen);
    log.addEventListener('keydown',e=>{
      const context=e.shiftKey&&e.key==='F10';
      if(e.defaultPrevented||e.isComposing||e.keyCode===229||e.ctrlKey||e.altKey||e.metaKey||e.shiftKey&&!context&&e.key!=='E'||
        e.getModifierState('AltGraph')||browseBlocked()) return;
      const from=e.target, key=e.key, arrow=key==='ArrowDown'?1:key==='ArrowUp'?-1:0;
      if(from!==document.activeElement||e.repeat&&!arrow) return;
      if(browsing&&from===browsing) {
        if(key==='Escape') return exitBrowse(log,e);
        if(key==='e'||key==='E') {
          const row=browsePosts.get(browsing), input=browseInput, thread=log===threadLog;
          if(row&&canMutate(s,row,'channel.edit')&&!s.mutating?.has(row.id)) {
            editPost(row,thread,()=>{if(!input) browse(log,findPost(row.id,thread),true);
              else if(input.checkVisibility()&&!input.readOnly&&!input.disabled) focusInPlace(input);});e.preventDefault();
          }
          return;
        }
        if(key==='Enter'||context) {if(rowOpeners.get(browsing)?.()) e.preventDefault();return;}
        if(!arrow) return;
        const rows=browseRows(log), i=rows.indexOf(browsing)+arrow, next=i>=0&&rows.at(i);
        if(next) {browse(log,next,true);e.preventDefault();}
        else if(arrow>0) exitBrowse(log,e);
      } else if(from===log&&key==='Enter'&&startBrowse(log)) e.preventDefault();
    },listen);
  }
  const mac=navigator.platform.startsWith('Mac');
  function pickerHint() {
    newMessage.ariaKeyShortcuts=fine.matches?(mac?'Meta+K':'Control+K'):null;
    if(fine.matches) newMessage.title=mac?'⌘K':'Ctrl+K';else newMessage.removeAttribute('title');
  }
  fine.addEventListener('change',pickerHint);pickerHint();
  function pageKey(e:KeyboardEvent):void {
    if(!s||e.defaultPrevented||e.repeat||e.isComposing||e.keyCode===229||e.getModifierState('AltGraph')) return;
    const from=e.target===document.body||e.target===document.documentElement?newMessage:e.target;
    const inside=from instanceof HTMLElement&&app.contains(from);
    const desktopKey=inside&&fine.matches&&s.pane!=='settings'&&s.phase!=='identity'&&s.phase!=='origin';
    if(e.key==='Escape'&&plainKey(e)&&!app.querySelector('dialog:modal')) {
      if(from===browsing&&!getSelection()?.isCollapsed) return;
      if(desktopKey) {
        const [first,second]=from.closest('#channel-form')?[channelForm,threadForm]:[threadForm,channelForm];
        if(first.dismissPopup()||second.dismissPopup()) {e.preventDefault();return;}
      }
      if(!editing&&(s.detail&&!s.detail.page||desktopKey&&s.pane==='thread')) {e.preventDefault();stepBack();}
      return;
    }
    if(!desktopKey||e.shiftKey) return;
    const jump=e.key.toLowerCase()==='k'&&e.metaKey===mac&&e.ctrlKey!==mac&&!e.altKey;
    const direction=e.altKey&&!e.metaKey&&!e.ctrlKey?(e.key==='ArrowDown'?1:e.key==='ArrowUp'?-1:0):0;
    if(!jump&&!direction) return;
    if(picker.open ? !picker.contains(from) : editing||from.isContentEditable||
      (from.matches('input,select,textarea')&&!from.matches('.compose textarea'))||channelForm.popup()||threadForm.popup()) return;
    if(jump) {if(openPicker(from)) e.preventDefault();return;}
    if(!isConversationPane(s.pane)||app.querySelector('dialog[open]')||!nav.checkVisibility()||
      from instanceof HTMLTextAreaElement&&(!/^(Win|Linux)/.test(navigator.platform)||from.value||from.readOnly||from.disabled||
        from.selectionStart!==from.selectionEnd||!from.checkVisibility())) return;
    const rows=[...nav.querySelectorAll<HTMLButtonElement>('button[data-channel]:enabled')]
      .filter(b=>!b.closest('[inert],details:not([open])')&&b.checkVisibility({visibilityProperty:true}));
    const at=rows.findIndex(b=>b.dataset.channel===s.channel), next=at+direction;
    const channel=at>=0&&next>=0&&rows.at(next)?.dataset.channel;
    if(channel) {e.preventDefault();emit({type:'select',channel});}
  }
  document.onkeydown=pageKey;
  const composer = (id:string) => {
    const form=get<HTMLFormElement>(`${id}-form`), readOnly=get(`${id}-readonly`);
    if(!form.querySelector('textarea')) form.prepend(get<HTMLTemplateElement>('compose-controls').content.cloneNode(true));
    function part<T extends HTMLElement=HTMLElement>(selector:string) {
      const node=form.querySelector<T>(selector);if(!node) throw new Error(`Missing composer control: ${selector}`);return node;
    }
    const input=part<HTMLTextAreaElement>('textarea'), send=part<HTMLButtonElement>('button[type=submit]'), hint=part('p');
    const placeholder=part('.compose-placeholder'), guide=part('.compose-quote-guide'), strip=part('.picks');
    const share=form.querySelector<HTMLInputElement>('input[type=checkbox]');
    const attach=part<HTMLButtonElement>('.attach-plus'), attachChoices=part('.attach-choices');
    let key='', measured='', width=0, preparing=false, controls=()=>{};
    const mentions=part('.mention-picks');mentions.id=`${id}-mentions`;input.setAttribute('aria-controls',mentions.id);
    let armed=false, selected=0, choices:string[]=[];
    const closeMentions=()=>{armed=false;mentions.hidden=true;input.removeAttribute('aria-activedescendant');};
    const optionId=(seat:string)=>`${mentions.id}-${seat}`;
    const range=()=>!input.readOnly&&input===document.activeElement&&armed?mentionRange(input.value,input.selectionStart,input.selectionEnd):undefined;
    function showMentions() {
      const span=range();choices=span?mentionChoices(channel,s.seatIds??[],span.query):[];
      mentions.hidden=!choices.length;selected=Math.max(0,Math.min(selected,choices.length-1));
      list(mentions,choices,seat=>seat,seat=>{
        const option=el('li','',`@${seat}`);option.id=optionId(seat);option.setAttribute('role','option');option.onclick=()=>pickMention(seat);return option;
      },seat=>seat);
      const choice=choices.at(selected);
      if(choice) input.setAttribute('aria-activedescendant',optionId(choice));
      else input.removeAttribute('aria-activedescendant');
      for(const [i,node] of Array.from(mentions.children).entries()) node.setAttribute('aria-selected',String(i===selected));
    }
    function pickMention(seat:string) {
      const span=range();if(!span||!mentionChoices(channel,s.seatIds??[],span.query).includes(seat)) return;
      closeMentions();input.setRangeText(`@${seat}${span.end===input.value.length?' ':''}`,span.start,span.end,'end');edit();
    }
    mentions.onpointerdown=e=>e.preventDefault(); // Keep the textarea focused for mouse and touch picks.
    input.addEventListener('blur',closeMentions);input.addEventListener('selectionchange',showMentions);
    const showChoices=(open:boolean)=>{
      attachChoices.hidden=!open;
      attach.setAttribute('aria-expanded',String(open));
    };
    attach.onclick=()=>showChoices(attachChoices.hidden);
    function dismissPopup() {
      if(mentions.checkVisibility()) closeMentions();
      else if(attachChoices.checkVisibility()) {showChoices(false);attach.focus();}
      else return false;
      return true;
    }
    attach.parentElement?.addEventListener('keydown',e=>{
      if(e.key==='Escape'&&plainKey(e)&&!e.repeat&&!attachChoices.hidden&&dismissPopup()) e.preventDefault();
    });
    async function pickFiles(target:string,selected:File[],photo?:boolean) {
      if(!target||key!==target||preparing||!selected.length) return;
      const files=selected.slice(0,maxPhotos-(s.photos.get(target)?.length??0));
      preparing=true;controls();let problem='';
      for(const file of files) {
        try {emit({type:'pick',key:target,...await preparePick(file,photo??file.type.startsWith('image/'))});}
        catch(error) {if(error instanceof Error) problem=error.message;}
      }
      preparing=false;controls();
      if(problem||selected.length>files.length) emit({type:'photo-error',key:target,message:problem||'8 files at most'});
    }
    const options=attachChoices.querySelectorAll('button');
    for(const [i,picker] of form.querySelectorAll<HTMLInputElement>('input[type=file]').entries()) {
      let chosenFor='';
      const option=options.item(i), photo=picker.accept==='image/*';
      if(option) option.onclick=()=>{chosenFor=key;showChoices(false);attach.focus();picker.click();};
      picker.addEventListener('change',()=>{
        const target=chosenFor, selected=Array.from(picker.files??[]);
        picker.value='';chosenFor='';void pickFiles(target,selected,photo);
      });
    }
    input.addEventListener('paste',e=>{
      const data=e.clipboardData;
      if(!data?.files.length) return;
      // A native files-only paste can erase the textarea's selection.
      if(!data.getData('text/plain')) e.preventDefault();
      if(!form.hidden&&!input.readOnly&&s.phase==='live') void pickFiles(key,Array.from(data.files));
    });
    const syncQuoteScroll=()=>{if(!guide.hidden) guide.scrollTop=input.scrollTop;};
    input.addEventListener('scroll',syncQuoteScroll,{passive:true});
    function fit(force=false) {
      const next=input.getBoundingClientRect().width, text=input.value, edited=text!==measured;
      if(!next) {width=0;return;}
      if(!force&&next===width&&!edited) return;
      width=next;measured=text;
      const top=input.scrollTop;
      input.style.blockSize='auto';
      if(text) input.style.blockSize=`${input.scrollHeight}px`;
      input.scrollTop=top;
      if(edited) {
        const rows=quoteDraftRows(text);
        guide.hidden=!rows;
        guide.replaceChildren(...(rows?.map(row=>el('div',row.quote?'compose-quote-line':'',row.text))??[]));
      }
      syncQuoteScroll();
    }
    function edit(checked?:boolean){if(key) emit({type:'draft',key,text:input.value,start:input.selectionStart,end:input.selectionEnd,share:checked});}
    input.addEventListener('input',()=>{armed=true;selected=0;edit();});input.addEventListener('select',()=>edit());
    share?.addEventListener('change',()=>edit(share.checked));
    function browseFromInput(inThread:boolean,from:HTMLTextAreaElement):boolean {
      if(!mounted||!channel||from!==document.activeElement||from.value!==''||from.selectionStart!==from.selectionEnd||
        from.disabled||from.readOnly||!from.checkVisibility()||preparing||s.photos.get(key)?.length||s.attempts.has(key)||browseBlocked()) return false;
      // postList keeps an outbox article here until its canonical row is reconciled.
      if((inThread?replies:postBox).querySelector('.outbox')||(inThread&&!s.thread)) return false;
      return startBrowse(inThread?threadLog:channelLog,from);
    }
    input.addEventListener('keydown',e=>{
      if(!mentions.hidden&&plainKey(e)&&['ArrowUp','ArrowDown','Enter','Escape'].includes(e.key)) {
        e.preventDefault();
        if(e.key==='Escape') closeMentions();
        else if(e.key==='Enter') {const seat=choices.at(selected);if(seat&&!e.repeat) pickMention(seat);}
        else {
          selected=(selected+choices.length+(e.key==='ArrowUp'?-1:1))%choices.length;showMentions();
          mentions.children.item(selected)?.scrollIntoView({block:'nearest'});
        }
        return;
      }
      if(e.key==='ArrowUp'&&plainKey(e)&&!e.repeat&&!e.getModifierState('AltGraph')&&browseFromInput(id==='thread',input)) {e.preventDefault();return;}
      const action=enterAction(e,navigator.maxTouchPoints>0||coarse.matches,!send.disabled&&!input.readOnly);
      if(action!=='native') e.preventDefault();
      if(action==='send') form.requestSubmit(send);
    });
    form.addEventListener('submit',e=>{
      e.preventDefault();
      if(!key||send.disabled) return;
      closeMentions();if(document.activeElement===send) focusInPlace(input);
      emit({type:'submit',key,retry:s.attempts.get(key)?.phase==='unknown'});
    });
    return {fit,closeMentions,dismissPopup,popup:()=>mentions.checkVisibility()||attachChoices.checkVisibility(),focus(heading:HTMLElement){
      focusInPlace(!input.readOnly&&!form.hidden?input:heading);
    },paint(next:string,copy:string,present:boolean,writable:boolean){
      const draft=s.drafts.get(next), attempt=s.attempts.get(next), changed=key!==next;key=next;
      form.hidden=!present||!writable;readOnly.hidden=!present||writable;
      say(placeholder,copy); input.placeholder=copy; input.setAttribute('aria-label',copy); input.readOnly=!!attempt;
      const text=draft?.text??'', checked=attempt?attempt.params.also_in_chat===true:draft?.share===true;
      if(input.value!==text||changed) {input.value=text;input.setSelectionRange(draft?.start??0,draft?.end??0);}
      if(share) {
        share.checked=checked;share.parentElement?.toggleAttribute('hidden',!s.canShare&&!checked);share.disabled=!!attempt;
      }
      const live=present&&writable&&s.phase==='live', photos=s.photos.get(next)??[];
      const blocked=checked&&!s.canShare&&(!!attempt||photos.length>0);
      if(!live||attempt||changed) closeMentions();else showMentions();
      const queueable=present&&writable&&!photos.length&&!attempt&&s.phase!=='identity'&&s.phase!=='origin';
      const control=sendControl(queueable||live&&!blocked,text,attempt?.phase,photos.length>0);
      if(changed) showChoices(false);
      strip.hidden=!photos.length;
      list(strip,photos,p=>p.id,p=>{
        const tile=p.photo?el('div'):el('span','file-chip',p.name);
        if(p.photo) {
          const canvas=el('canvas'), bytes=blob(p.id);
          if(bytes) preview(canvas,bytes);
          tile.append(canvas);
        } else tile.append(el('small','',fileDetails(p.name,p.size)));
        const remove=button('×',()=>emit({type:'remove-photo',key:next,id:p.id}));
        remove.setAttribute('aria-label',`Remove ${p.name}`);tile.append(remove);return tile;
      },p=>p.id);
      controls=()=>{
        send.disabled=preparing||control.disabled;
        attach.disabled=preparing||!live||!!attempt||photos.length>=maxPhotos;
        if(attach.disabled) showChoices(false);
        for(const b of strip.querySelectorAll('button')) b.disabled=preparing||!!attempt;
      };
      controls();send.toggleAttribute('data-retry',control.retry);
      if(send.getAttribute('aria-label')!==control.label) send.setAttribute('aria-label',control.label);
      const feedback=s.wakeSummary?.key===next?s.wakeSummary.text:'';
      say(hint,attempt?.phase==='sending'?'Sending…':attempt?'Not sure it sent.'+(blocked?' Update the daemon to retry.':''):s.notices.get(next)??feedback);
      fit();
    }};
  };
  const channelForm=composer('channel'), threadForm=composer('thread');
  const activityLines=[channelLog,threadLog].map(log=>{
    const node=el('div','activity');node.setAttribute('role','status');log.after(node);return node;
  });
  // The logs and their sibling editors get the same pane width changes.
  function fitFonts(){refont=true;readSoon();}
  document.fonts.addEventListener('loadingdone',fitFonts);
  const question=(r:PostRow)=>!r.thread?s.decisions.find(d=>d.channel===r.channel&&d.post_id===r.id):undefined;
  const actionSig=(q:DecisionRow|undefined)=>q&&[q,s.phase,busy,s.answers.get(q.id),s.notices.get(q.id)];
  function decisionButton(a:DecisionAction,disabled:boolean,retry=false) {
    const b=button(retry?'Retry':actionLabel(a),from=>{
      const send=(action:DecisionAction)=>emit({type:'decision',action});
      if(a.option===undefined) confirm(from,'Withdraw this decision?',
        'This closes the request without choosing an option.','Confirm withdrawal',reason=>send({id:a.id,reason}),a,retry);
      else if(a.pick!==undefined&&a.pick!==a.option) confirm(from,`Overrule with ${a.option}?`,
        `The work done on ${a.pick} is reopened and its owner is told.`,'Confirm overrule',()=>send(a),a);
      else send(a);
    });
    b.disabled=disabled;return b;
  }
  function actions(q:DecisionRow) {
    const out=el('div','opts'), pending=s.answers.get(q.id), disabled=s.phase!=='live'||busy;
    const id=q.id, pick=provisionalPick(q);
    for(const option of allowedOptions(q)) out.append(decisionButton({id,option,pick},disabled||!!pending));
    if(q.status==='pending') out.append(decisionButton({id},disabled||!!pending));
    const msg=pending ? (pending.phase==='unknown'?decisionFailure(pending.action):'Checking answer…') : s.notices.get(id);
    if(msg) out.append(el('small','ask-state',msg));
    if(pending?.phase==='unknown' && matchesAction(q,pending.action)) out.append(
      el('small','',actionLabel(pending.action)),decisionButton(pending.action,disabled,true));
    return out;
  }
  let editing:{id:PostId;thread:boolean;form:HTMLFormElement;field:HTMLTextAreaElement;save:HTMLButtonElement}|undefined;
  const editor=(r:PostRow,thread:boolean)=>editing?.id===r.id&&editing.thread===thread ? editing : undefined;
  function editPost(r:PostRow,thread:boolean,restore?:()=>void) {
    const form=el('form','post-tools edit-post'), field=el('textarea'), save=el('button','','Save');
    field.value=r.body;field.setAttribute('aria-label','Edit message');field.oninput=()=>field.setCustomValidity('');
    const close=()=>{
      // render drops the editor on a view/entry change; never refocus a reused composer.
      if(!mounted||editing?.form!==form) return;
      editing=undefined;render(s,entry);
      restore?.();
    };
    form.onsubmit=e=>{
      e.preventDefault();if(save.disabled) return;
      const body=field.value, problem=bodyError(body,r.attachments.length>0);
      field.setCustomValidity(problem==='blank'?'Write a message first.':problem?'Message is over 16 KiB.':'');
      if(field.reportValidity()) emit({type:'post-change',method:'channel.edit',params:{post:r.id,body},onSent:()=>{
        if(editing?.form===form) close();
      }});
    };
    form.append(field,save,button('Cancel',close));editing={id:r.id,thread,form,field,save};render(s,entry);field.focus();
  }
  const postTools=(r:PostRow)=>[canMutate(s,r,'channel.edit'),canMutate(s,r,'channel.remove'),canMutate(s,r,'channel.react'),s.mutating?.has(r.id),s.notices.get(r.id)] as const;
  function reactionButton(row:PostRow,emoji:(typeof reactionEmoji)[number],i:number,close=false) {
    const r=row.reactions?.find(r=>r.emoji===emoji), name=reactionNames.at(i)??emoji;
    const chip=button(r?.count?`${emoji} ${r.count}`:emoji,()=>{
      if(close) closeActions();
      emit({type:'post-change',method:'channel.react',params:{post:row.id,emoji}});
    },'reaction');
    chip.dataset.emoji=emoji;chip.setAttribute('aria-label',r?.count?`${name}, ${r.count}`:name);
    chip.setAttribute('aria-pressed',String(!!r?.mine));chip.disabled=!!s.mutating?.has(row.id);
    return chip;
  }
  function avatar(author:string) {
    const face=el('span','avatar',initials(author));face.setAttribute('aria-hidden','true');
    if(author!=='owner') face.style.backgroundColor=tint(author);
    return face;
  }
  function post(row:PostRow,thread:boolean,quote?:string) {
    const article=el('article','msg');browsePosts.set(article,row);article.dataset.postId=article.dataset.scrollId=row.id;
    if(incomingOwnerMention(row)) article.classList.add('msg--mentioned');
    article.tabIndex=-1;
    const meta=el('div','meta'), author=el('strong','author',person(row.author,channel));
    if(row.session_id) {author.title=`${row.author} · ${row.session_id}`;author.tabIndex=0;author.setAttribute('aria-label',author.title);}
    const time=el('time','',clock.format(new Date(row.posted_at)));time.dateTime=row.posted_at;meta.append(avatar(row.author),author,time);
    if(row.kind==='question') meta.append(el('span','tag','Question'));
    const body=el('div',row.removed?'body post-status':'body');
    const tags=new Set(row.mentions.flatMap(m=>m==='owner'?['@owner','@you']:'seat' in m?[`@${m.seat}`,`@${person(m.seat,channel)}`]:[`@${m.group.project}/${m.group.name}`,`@${m.group.name}`]));
    const former=new Set(channel?.former.flatMap(a=>[`@${a}`,`@${person(a,channel)}`]));
    appendBody(body,parseMessage(row.body),(into,prose)=>{
      for(const text of prose.split(/(@[\w-]+(?:\/[\w-]+)?)/g)) {
        into.append(former.has(text)?el('span','mention',`${text} (closed)`):tags.has(text)?el('span','mention',text):document.createTextNode(text));
      }
    });
    article.append(meta);
    const root=row.thread;
    if(!thread&&root&&row.shared) {
      const label='Replied in a thread';
      article.append(quote?button(`${label} · ${quote}`,()=>emit({type:'thread',id:root}),'reply-count quote'):el('small','quote',label));
    }
    article.append(body);
    const stored=row.author==='owner'&&!row.removed?previews.get(row.id):undefined;
    const links=stored&&new Set([...body.querySelectorAll('a')].map(a=>pageUrl(a.href)));
    const cards=stored&&links?stored.filter(c=>links.has(c.url)):[];
    const removePreview=(url:string)=>{if(canMutate(s,row,'channel.remove')) void previews.remove(row.id,url);};
    if(cards.length) {
      const list=el('div','previews');
      for(const card of cards) {
        const node=el('div','preview'), title=el('a','',card.title);
        outward(title,card.url);node.append(el('small','',card.site),title);
        if(card.description) node.append(el('p','',card.description));
        if(canMutate(s,row,'channel.remove')) {
          const remove=button('×',()=>removePreview(card.url),'preview-remove');remove.ariaLabel='Remove preview';node.append(remove);
        }
        list.append(node);
      }
      article.append(list);
    }
    if(row.attachments.length) {const files=el('div','files');files.append(...row.attachments.map(path=>attachment(path)));article.append(files);}
    if(row.edited&&!row.removed) article.append(el('small','post-status','edited'));
    const end=el('span','sentinel');end.dataset.end=row.id;article.append(end);
    const q=question(row);
    if(q) article.append(actions(q));
    if(!thread&&!row.thread) {
      if(row.replies) {
        const reply=button(`${row.replies} ${row.replies===1?'reply':'replies'}`,()=>emit({type:'thread',id:row.id}),'reply-count');
        if(row.last_reply_at&&Number.isFinite(Date.parse(row.last_reply_at))) {
          const last=el('time');last.dateTime=row.last_reply_at;last.title=new Date(last.dateTime).toLocaleString();reply.append(last);
        }
        article.append(reply);
      }
    } else if(!row.thread) article.classList.add('thread-root');
    const [canEdit,,canReact,pending,notice]=postTools(row), edit=!row.removed&&editor(row,thread);
    const tools=el('div','post-tools');
    if(edit) {body.hidden=true;edit.save.disabled=!canEdit||!!pending;body.after(edit.form);}
    if(!row.removed) for(const [i,emoji] of reactionEmoji.entries()) {
      const r=row.reactions?.find(r=>r.emoji===emoji);
      if(r?.count) tools.append(canReact?reactionButton(row,emoji,i):el('span','post-status',`${emoji} ${r.count}`));
    }
    if(notice) tools.append(el('small','ask-state',notice));
    if(tools.childElementCount) article.append(tools);
    article.append(actionTrigger(article,row.body,()=>findPost(row.id,thread),(restore,copy)=>{
      const [edit,remove,react,pending]=postTools(row), controls:HTMLElement[]=[];
      if(react) {
        const group=el('div','post-tools');group.setAttribute('role','group');group.setAttribute('aria-label','Choose reaction');
        group.append(...reactionEmoji.map((emoji,i)=>reactionButton(row,emoji,i,true)));controls.push(group);
      }
      const primary=[copy];if(!thread&&!row.thread&&channel?.writable) primary.unshift(choice(button('Reply in thread',()=>{
        closeActions(false);emit({type:'thread',id:row.id});
        if(!fine.matches) focusInPlace(threadTitle);
      }),'reply'));controls.push(tiles(...primary));
      if(!editor(row,thread)) {
        if(edit) {
          const action=button('Edit',()=>{closeActions(false);editPost(row,thread);});action.disabled=!!pending;controls.push(choice(action,'edit'));
        }
        if(remove) {
          const action=button('Remove',()=>{closeActions(false);confirm(restore,'Remove this message?',
            'A removed line stays in the conversation.','Remove message',()=>emit({type:'post-change',method:'channel.remove',params:{post:row.id}}));});
          action.disabled=!!pending;controls.push(choice(action,'remove'));
          for(const card of cards) controls.push(choice(button(cards.length===1?'Remove preview':`Remove preview: ${card.title}`,()=>{
            closeActions();removePreview(card.url);
          }),'remove'));
        }
      }
      return controls;
    }));
    return article;
  }
  const localKey=(item:OutboxItem)=>`queued:${item.params.client_key}`;
  const scrollRow=(box:HTMLElement,key:string)=>box.querySelector<HTMLElement>(`[data-scroll-id="${CSS.escape(key)}"]`);
  function pendingPost(box:HTMLElement,item:OutboxItem,statusOnly=false) {
    const node=el('article',item.done?'msg outbox sent':'msg outbox'), key=localKey(item);
    node.tabIndex=-1;node.dataset.scrollId=key;
    const meta=el('div','meta');meta.append(avatar('owner'));node.append(meta);
    if(!statusOnly) {meta.append(el('strong','author','You'));node.append(el('div','body',item.params.body));}
    if(box===recoveryRows) {
      const target=conversation(item.channel), name=item.params.to??(target?label(target):item.channel.includes('+')?item.channel:`#${item.channel}`);
      meta.append(el('small','where',item.params.reply_to?`Reply in ${name}`:name));
    }
    if(!item.done) {
      const status=el('small','post-status',item.failed?'Not sent'+(item.params.to&&!conversation(item.channel)?': recipient unconfirmed':''):'Sending…');status.setAttribute('role','status');node.append(status);
    }
    node.append(actionTrigger(node,item.params.body,()=>scrollRow(box,key),(_,copy)=>{
      if(!item.failed) return [tiles(copy)];
      const action=(name:string,type:'outbox-retry'|'outbox-delete')=>button(name,()=>emit({type,id:item.params.client_key,
        onFailure:()=>say(clipboardStatus,"Couldn't change the outbox in this tab."),
      }));
      return [tiles(...(box===recoveryRows&&!item.params.to?[]:[choice(action('Retry','outbox-retry'),'retry')]),copy),choice(action('Delete','outbox-delete'),'remove')];
    }));
    return node;
  }
  function postList(box:HTMLElement,rows:readonly PostRow[],inThread:boolean,quote?:(r:PostRow)=>string|undefined) {
    const local=s.outbox.filter(o=>o.channel===s.channel&&(inThread?o.params.reply_to===s.thread:
      !o.params.reply_to||o.params.also_in_chat));
    // History has no key. Keep it visible and show just the local status until exact proof.
    const statusOnly=(o:OutboxItem)=>o.floor!==undefined&&!o.id&&!o.failed&&rows.some(r=>r.native&&r.author==='owner'&&
      o.params.reply_to===r.thread&&beforeId(`m${BigInt(o.floor??0)}`,r.id));
    const same=new Map(local.filter(o=>o.id).map(o=>[o.id,localKey(o)]));
    const pending=local.filter(o=>!rows.some(r=>r.id===o.id));
    const items=[...rows,...pending], log=inThread?threadLog:channelLog;
    // Only an explicitly browsed copy owns recovery; the same post can occur in both logs.
    const id=browsing&&browsing===document.activeElement&&box.contains(browsing)?browsing.dataset.postId:undefined;
    const input=browseInput;
    if(!items.length) {if(id) browse(log,null);return 0;}
    for(const label of box.querySelectorAll('.day-line')) label.remove();
    const prior=new Map([...box.querySelectorAll<HTMLElement>('[data-post-id]')].map(n=>[n.dataset.postId,n.dataset.key]));
    const displayId=(r:PostRow|OutboxItem)=>'params' in r?localKey(r):same.get(r.id)??prior.get(r.id)??r.id;
    const active=document.activeElement;
    const control=active instanceof HTMLButtonElement&&box.contains(active)&&active.matches('.message-trigger,.reaction,.preview-remove')?active:undefined;
    const focus=control?.closest<HTMLElement>('.msg')?.dataset;
    list(box,items,displayId,r=>{
      const row='params' in r?pendingPost(box,r,statusOnly(r)):post(r,inThread,quote?.(r));row.dataset.scrollId=displayId(r);return row;
    },r=>JSON.stringify('params' in r?[r,statusOnly(r)]:[r,channel?.former,postTools(r),!!editor(r,inThread),
      !inThread&&[quote?.(r),channel?.writable],actionSig(question(r)),previews.get(r.id)]));
    if(id&&document.activeElement===document.body) browse(log,findPost(id,inThread),false,input);
    if(focus&&!control?.isConnected) {
      const row=focus.postId?findPost(focus.postId,inThread):scrollRow(box,focus.scrollId??'');
      const next=[...row?.querySelectorAll<HTMLButtonElement>('.reaction')??[]]
        .find(b=>!b.disabled&&b.dataset.emoji===control?.dataset.emoji);
      focusInPlace(next??row?.querySelector<HTMLElement>('.message-trigger')??row);
    }
    // Post-only boxes now contain exactly the keyed rows in display order.
    // Patch headers so a new neighbor never replaces a control in a surviving row.
    const target=s.pane===(inThread?'thread':'channel')?s.opening?.target:undefined, now=Date.now();
    const nodes=[...box.children], days=new Set<string>();
    let previous:GroupRow|undefined, atNew:HTMLElement|undefined;
    for(const [i,row] of rows.entries()) {
      const node=nodes.at(i) as HTMLElement, meta=node.firstElementChild as HTMLElement;
      if(!inThread&&!row.thread&&row.replies&&row.last_reply_at) {
        const last=node.querySelector('.reply-count time');
        if(last) say(last,` · last reply ${replyAge(row.last_reply_at,now)}`);
      }
      const date=new Date(row.posted_at), author=row.author;
      const boundary=!!(row.decision||row.kind==='question'||(inThread?!row.thread:row.thread||row.replies||question(row)));
      if(row.id===target) { atNew=node;previous=undefined; }
      const next={author,at:+date,day:date.toDateString(),boundary}, hide=continuesMessage(previous,next);
      if(!days.has(next.day)) {
        days.add(next.day);node.before(el('div','day-line',date.toLocaleDateString(undefined,{dateStyle:'medium'})));
      }
      previous=next;
      if(meta.hidden===hide) continue;
      const hadFocus=hide&&meta.contains(document.activeElement);
      meta.hidden=hide;
      if(hide) {
        node.title=[author==='owner'?'You':author,date.toLocaleString(),row.session_id].filter(Boolean).join(' · ');
        node.setAttribute('aria-label',node.title);
      } else {node.title='';node.removeAttribute('aria-label');}
      if(hadFocus) focusInPlace(node);
    }
    atNew?.before(divider);
    return items.length;
  }
  function channelItems(holder:Element,rows:ChannelRow[],personal:boolean,archived=false) {
    const enabled=!!archive.snapshot().layout, phoneActions=personal&&phoneRail.matches&&!!sections.snapshot().layout;
    const options=(c:ChannelRow)=>phoneActions||enabled&&(c.section!=='system'||archived);
    list(holder as HTMLElement,rows,c=>c.id,c=>{
      const b=button('',(_,e)=>activateChat(e,c.id),'item');b.dataset.channel=b.dataset.scrollId=c.id;
      if(personal) b.dataset.sectionRow='';
      if(c.id===s.channel) b.setAttribute('aria-current','true');
      const marker=el('span','marker',c.kind==='project'?'#':'');marker.style.color=tint(c.members.find(m=>m.address!=='owner')?.address??c.id);
      const name=el('span','item-name');name.append(contextName(label(c),contextPeer(c)));b.append(marker,name);
      const role=seatRole(c);
      if(role||!c.writable) b.append(el('small','ro',c.writable?role:'read only'));
      if(c.unread) {b.classList.add('unread');b.append(el('span','badge',String(c.unread)));}
      if(!options(c)) return b;
      const line=el('div','archive-line'), action=button(archived?'Restore':'⋯',t=>archived?restore(c.id):moveRow(b,t),'section-options');
      if(!personal&&!archived) b.dataset.sectionRow='archive-only';
      if(!archived) action.setAttribute('aria-haspopup','dialog');
      action.ariaLabel=(archived?'Restore ':'Actions for ')+label(c);
      line.append(b,action);return line;
    },c=>JSON.stringify([c.kind,c.members.map(m=>m.address),c.unread,c.writable,c.section,c.former,c.id===s.channel,options(c)]));
  }
  function renderDetails(title:string,key:string,namesChanged:boolean) {
    const tab=s.detail?.tab;
    detailsOpen.hidden=!channel||!!s.thread;
    detailsOpen.ariaExpanded=String(!!tab&&!s.detail?.page);
    say(detailsTitle,desktop.matches?'Details':title);
    for(const [name,b] of tabButtons) b.setAttribute('aria-pressed',String(name===tab));
    fileBox.hidden=tab!=='files';infoBox.hidden=!tab||tab==='files';
    const files=channel&&tab==='files'?detailFiles(channel.id,s.histories,s.heads):[];
    const photos=files.filter(f=>f.photo), docs=files.filter(f=>!f.photo);
    for(const [box,rows] of [[photoBox,photos],[docBox,docs]] as const)
      list(box,rows.slice(0,fileLimit),f=>f.key,f=>attachment(f.path,f),f=>JSON.stringify([f,s.phase==='live']));
    for(const [row,cancel] of thumbnails) if(!row.isConnected||s.phase!=='live') cancel();
    say(get('details-count'),String(photos.length));
    unrevealed=photos.length>fileLimit||docs.length>fileLimit;
    moreFiles.hidden=!unrevealed&&!s.histories.get(key)?.older;moreFiles.disabled=!unrevealed&&s.phase!=='live';
    if(tab==='files'&&!files.length) empty(docBox,'No files in loaded history.');
    const dashboardChannel=tab==='dashboard'&&s.phase==='live'?channel?.id:undefined;
    showDashboard(dashboardChannel,s.detail?.page);
    if(tab==='dashboard'&&!dashboardChannel) empty(infoBox,'Dashboard unavailable.');
    if(tab==='members'&&channel&&namesChanged) {
      const people=el('ul');
      for(const {address} of channel.members) {
        const row=el('li');row.append(contextName(person(address,channel),contextPeer(channel,address),true));people.append(row);
      }
      infoBox.replaceChildren(el('h3','','Members'),people);
      if(channel.kind==='project') infoBox.append(el('p','','@mention someone to wake them. Keep replies and files in a thread. Check Woken, Unavailable or Unresolved.'));
    }
  }
  function render(state:ChatState,nextEntry?:number,activation?:ChatActivation) {
    const previousPane=s?.pane, departed=s&&(!sameView(s,state)||entry!==nextEntry), phaseChanged=s?.phase!==state.phase, listChanged=s?.channels!==state.channels;
    // Opening a new entry from Details is not Back to the invoking button.
    const returning=previousPane==='details'&&!activation&&(nextEntry??0)<=(entry??0);
    const contextChanged=s?.context!==state.context, namesChanged=departed||listChanged;
    if(s?.channel!==state.channel) fileLimit=24;
    if(departed||state.phase==='identity'||!state.postMethods?.includes('channel.edit')) editing=undefined;
    // Explicit links can reuse the same history entry. Close the browsing sheet before painting the target.
    const linkedBrowse=opened?.fromBrowse&&state.focus&&state.focus.serial!==focused;
    if(departed||linkedBrowse||state.phase==='identity'||state.phase==='origin') {clearBrowse();press.cancel();closeActions(false);}
    if(departed||state.phase!=='live') menu.close(false);
    const field=editing?.field===document.activeElement?editing?.field:undefined;
    for(const pos of positions) {
      if(state.phase==='identity') pos.clear(); else pos.beforePatch();
    }
    divider.remove();
    if(s?.opening!==state.opening) {reachedNew=false;jumpNew.hidden=true;}
    if(departed) {pull.cancel();app.dataset.refreshing='';channelForm.closeMentions();threadForm.closeMentions();}
    if(state.refreshing!==s?.refreshing) app.dataset.refreshing=state.refreshing??'';
    entry=nextEntry;s=state; busy=decisionBusy(s); channel=conversation(s.channel);
    app.dataset.phase=s.phase;app.dataset.pane=s.pane;app.dataset.thread=String(!!s.thread);
    settingsOpen.hidden=s.pane!=='home'||s.phase==='identity';
    newMessage.hidden=s.phase==='identity'||s.phase==='origin';
    const storage=archive.snapshot(), ids=storage.layout?.archived, archiveChanged=ids?ids!==hiddenIds:hiddenIds.length>0;
    hiddenIds=ids??[];
    if(!ids||departed&&!toast.childElementCount) toast.replaceChildren();
    if(picker.open) {
      if(departed||newMessage.hidden) closePicker(false);
      else if(phaseChanged) void loadPicker();
      else if(listChanged||archiveChanged) paintPicker();
    }
    const [dot,title,sub]=status[s.phase];bars.forEach(b=>say(b,dot));say(connLabel,app.dataset.refreshing?'Refreshing…':dot);
    banner.dataset.phase=s.phase;banner.hidden=!s.outboxPurgeFailed&&(!title||(s.phase==='reconnecting'&&!s.prolonged));
    if(bannerHead&&bannerSub) {say(bannerHead,title??'');say(bannerSub,s.outboxPurgeFailed?"Couldn't clear unsent messages on this device":sub??'');}
    const stranded=s.pane==='home'?s.outbox.filter(o=>o.failed&&!o.done):[];
    recovery.hidden=!stranded.length;
    say(recoveryTitle,`${stranded.length} ${stranded.length===1?'message':'messages'} not sent`);
    list(recoveryRows,stranded,localKey,o=>pendingPost(recoveryRows,o),o=>JSON.stringify([o,conversation(o.channel)?.members]));
    const active=s.channels.filter(c=>!hiddenIds.includes(c.id));
    const {layout:arrangement,ready,message}=sections.snapshot(), projected=projectSections(active,arrangement);
    custom=projected.custom;addSection.disabled=!ready||custom.length>=16;say(sectionNote,[message,storage.message].filter(Boolean).join(' '));
    const grouped=new Map<string,ChannelRow[]>([...custom.map(({id,rows})=>[`user:${id}`,rows] as const),['',projected.main]]);
    if(arrangement) grouped.set('+',[]);
    const first=[...grouped.keys()];
    for(const c of active) {
      const project=backstageProject(c);if(!project) continue;
      const rows=grouped.get(project);if(rows) rows.push(c);else grouped.set(project,[c]);
    }
    const railFocus=document.activeElement instanceof HTMLElement&&nav.contains(document.activeElement)?document.activeElement:null;
    list(nav,first.concat([...grouped.keys()].slice(first.length).sort(),ids?['*']:[]),key=>key,key=>{
      if(key==='*') {fold.hidden=false;return fold;}
      if(key==='+') return addSection;
      const id=key.startsWith('user:')?key.slice(5):'', section=el(key&&!id?'details':'section'), body=el('div');
      if(id) {
        section.dataset.userSection=id;body.id=`user-section-${id}`;
        const header=el('div','section-head'), fold=button('',b=>{body.hidden=!body.hidden;b.ariaExpanded=String(!body.hidden);press.check();contextDemand();},'sect');
        fold.ariaExpanded='true';fold.setAttribute('aria-controls',body.id);
        const actions=button('⋯',trigger=>menu.open({id,trigger},custom),'section-options');actions.setAttribute('aria-haspopup','dialog');
        header.append(fold,actions);section.append(header);
      } else if(key) section.append(el('summary','sect',`Behind the scenes · #${key}`));
      section.append(body);return section;
    },key=>key);
    for(const part of nav.children) if(part instanceof HTMLElement&&part.lastElementChild instanceof HTMLElement) {
      if(part===fold) {
        const rows=s.channels.filter(c=>hiddenIds.includes(c.id)), unread=rows.filter(c=>c.unread).length;
        say(summary.firstElementChild!,`Archived · ${hiddenIds.length} ${hiddenIds.length===1?'chat':'chats'}`);badge.hidden=!unread;say(badge,`${unread} unread`);
        channelItems(archivedBody,rows,false,true);
        list(missing,hiddenIds.filter(id=>!conversation(id)),id=>id,id=>button('Restore Unavailable conversation',()=>restore(id)),id=>id);
        if(!hiddenIds.length) empty(archivedBody,'No archived conversations');
        continue;
      }
      const key=part.dataset.key??'', rows=grouped.get(key)??[], user=custom.find(c=>c.id===part.dataset.userSection);
      if(!key) {
        if(!custom.length) chatsHeading.remove();
        else if(chatsHeading.parentElement!==part) part.prepend(chatsHeading);
      }
      if(user) {
        const fold=part.querySelector('.sect'), options=part.querySelector<HTMLButtonElement>('.section-options');
        if(fold) say(fold,user.name);
        if(options) {options.ariaLabel=`${user.name} section options`;options.disabled=!ready;}
      }
      if(!key&&!rows.length&&!custom.some(c=>c.rows.length)&&s.listSeq!==null) empty(part.lastElementChild,hiddenIds.length?'No active conversations':'No conversations yet — New message');
      else channelItems(part.lastElementChild,rows,!!user||!key);
    }
    if(railFocus?.dataset.channel&&!railFocus.isConnected&&document.activeElement===document.body) {
      const next=findRow(railFocus.dataset.channel,'');
      if(next?.checkVisibility()) focusInPlace(next);
    }
    for(const b of headerRestore) {b.hidden=!channel||!hiddenIds.includes(channel.id);b.disabled=!storage.ready;if(channel) b.ariaLabel='Restore '+label(channel);}
    for(const b of [...fold.querySelectorAll<HTMLButtonElement>('button:not([data-channel])'),...toast.querySelectorAll('button')]) b.disabled=!storage.ready;
    const {recipient}=s, key=scopeKey(s.channel??''), threadKey=scopeKey(s.channel??'',s.thread);
    const labelText=channel?label(channel):recipient?seatName(recipient):'';
    if(namesChanged) channelTitle.replaceChildren(contextName(labelText||'Welcome to atm chat',recipient??(channel&&contextPeer(channel))));
    if(contextChanged) app.querySelectorAll<HTMLElement>('.meter').forEach(paintContext);
    const note=channelTitle.firstElementChild?.lastElementChild?.textContent, subtitle=get('channel-people');
    subtitle.ariaHidden=note&&!recipient?'true':null;
    say(subtitle,recipient?`To: ${recipient}`:note??(channel?.kind==='project'?'Shared project conversation · @mention to wake someone':
      channel?channel.members.map(m=>person(m.address,channel)).join(', '):'Choose a conversation to read or reply.'));
    older.hidden=!s.histories.get(key)?.older;older.disabled=s.phase!=='live';
    const posts=channel?timeline(s,channel):[], selected=channel&&threadHead(s,channel.id,s.thread);
    const quote=(r:PostRow)=>{
      const parent=threadHead(s,r.channel,r.thread);
      if(!parent) return;
      return parent.body.trim().replace(/\s+/g,' ').replace(/^(.{96}).+/u,'$1…')||'Message';
    };
    if((!s.detail||desktop.matches)&&!postList(postBox,posts,false,quote)) empty(postBox,recipient?'Your first message starts this conversation. Nobody is woken until you send.':
      channel?(s.histories.has(key)?'No posts yet.':'Loading conversation…'):'Choose a conversation to read or reply.');
    renderDetails(labelText,key,namesChanged);
    back.hidden=!selected;say(threadTitle,'Thread');
    say(get('thread-subtitle'),selected?`in ${labelText}`:'');
    if(selected) {
      const shown=postList(replies,[selected,...roots(s,threadKey)],true);
      let end=replies.querySelector('.empty');
      if(shown<2) { if(!end) {end=el('p','empty');replies.append(end);} say(end,s.histories.has(threadKey)?'No replies yet.':'Loading conversation…'); }
      else end?.remove();
    } else replies.replaceChildren();
    press.check();menu.checkAnchor(replacementRow);if(opened&&!opened.row.isConnected) closeActions();
    const header=port().previousElementSibling;
    if(divider.isConnected&&header!==jumpNew.parentElement) header?.append(jumpNew);
    const peer=s.phase==='live'&&channel?.kind==='direct'&&channel.writable&&channel.members.length===2&&
      (!s.thread||selected)&&channel.members.some(m=>m.address==='owner')&&channel.members.find(m=>m.address.includes('/'));
    const availability=peer&&peer.state?`${labelText} · last reported ${peer.state}`:'';
    const activity=[...s.activity??[]].map(([seat,status])=>`${person(seat,channel)} ${status==='working'?'is working…':'needs you at the computer'}`).join(' · ');
    activityLines.forEach((node,i)=>say(node,s.pane===(i?'thread':'channel')?activity||availability:''));
    channelForm.paint(key,`Message ${labelText}`,!!(channel||recipient),channel?.writable??!!recipient);
    threadForm.paint(threadKey,'Reply in thread',!!selected,!!channel?.writable);
    sidePos.afterPatch('home');channelPos.afterPatch(key,entry);threadPos.afterPatch(threadKey,entry);
    detailsPos.afterPatch(s.detail?`details:${key}:${s.detail.tab}`:'',entry);
    if(s.focus&&s.focus.serial!==focused&&channelLog.clientHeight) {
      const match=[...postBox.children].find(e=>(e as HTMLElement).dataset.postId===s.focus?.id);
      if(match instanceof HTMLElement) {clearBrowse();focused=s.focus.serial;match.dataset.focus='true';focusInPlace(match);
        channelLog.scrollTop+=match.getBoundingClientRect().top-channelLog.getBoundingClientRect().top-channelLog.clientHeight/3;channelPos.saveCurrent();}
    }
    for(const row of postBox.children) if(row instanceof HTMLElement&&row.dataset.focus&&!s.focus) delete row.dataset.focus;
    if(viewer.open&&(departed||s.phase==='identity'||fileOrigin&&(!fileOrigin.isConnected||s.phase!=='live'))) {
      if(photoOrigin&&!departed) {historyNav.backPhoto();hidePhoto();} else {viewer.close();clearViewer();}
    }
    const action=confirmation?.action;
    if(confirmation && (departed||s.phase!=='live'||(action&&!matchesAction(s.decisions.find(q=>q.id===action.id),action)))) dismiss();
    if(field?.isConnected&&document.activeElement!==field) focusInPlace(field);
    if(s.pane==='settings'&&previousPane!=='settings') focusInPlace(settingsBack);
    if(previousPane==='settings'&&!settingsOpen.hidden) focusInPlace(settingsOpen);
    if(previousPane!=='details'&&s.detail) focusInPlace(tabButtons.get(s.detail.tab));
    if(returning&&(s.pane==='channel'||s.pane==='home')) focusInPlace(detailsOpen);
    else if((departed||activation)&&fine.matches&&activation!=='touch'&&!s.focus) {
      if(s.pane==='channel'||(s.pane==='home'&&previousPane==='thread'&&channel&&channelTitle.getClientRects().length))
        channelForm.focus(channelTitle);
      if(s.pane==='thread') threadForm.focus(threadTitle);
    }
    contextDemand();readSoon();
  }
  return {render,openPicker,hidePhoto,sections,archive,bookmarks:()=>positions.map(p=>p.marks()),dispose(){mounted=false;sections.dispose();archive.dispose();desktop.removeEventListener('change',layout);phoneRail.removeEventListener('change',redraw);removeEventListener('resize',contextDemand);if(picker.open) closePicker(false);
    for(const cancel of thumbnails.values()) cancel();
    pull.dispose();press.dispose();menu.close(false);closeActions(false);panel.replaceChildren(clipboardStatus);fold.hidden=true;nav.append(fold);toast.replaceChildren();
    showDashboard();clearViewer();if(confirmation) dismiss();
    clearBrowse();browseEvents.abort();for(const p of positions) p.dispose();
    document.removeEventListener('fullscreenchange',readSoon);
    photo.dispose();for(const log of logs) log.removeEventListener('scroll',readSoon);reader.disconnect();cancelAnimationFrame(reading);
    document.fonts.removeEventListener('loadingdone',fitFonts);fine.removeEventListener('change',pickerHint);
    if(document.onkeydown===pageKey) document.onkeydown=null;}};
}
