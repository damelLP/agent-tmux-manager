import type { Point } from './post-press.ts';
import type { SectionEdit } from './sections.ts';

type Hit={node:HTMLElement;cue:'rail-before'|'rail-after'|'rail-into';edit:SectionEdit};

export function beginSidebarDrag(port:HTMLElement,nav:HTMLElement,row:HTMLElement,label:string,start:Point) {
  const doc=port.ownerDocument, channel=row.dataset.channel, source=row.closest<HTMLElement>('[data-user-section]')?.dataset.userSection;
  const lift=doc.createElement('div');lift.className='rail-lift';lift.ariaHidden='true';lift.inert=true;lift.textContent=label;
  row.classList.add('rail-source');port.append(lift);
  let point=start, frame=0, marker:Hit|undefined;
  function position() {lift.style.left=`${point.x}px`;lift.style.top=`${point.y}px`;}
  position();
  const inside=({x,y}:Point,box:DOMRect)=>x>=box.left&&x<box.right&&y>=box.top&&y<box.bottom;
  function hit(p:Point,box:DOMRect):Hit|undefined {
    if(!inside(p,box)) return;
    const under=doc.elementFromPoint(p.x,p.y);
    const part=under?.closest<HTMLElement>('section');
    if(!part||part.parentElement!==nav||under?.closest('.section-options')) return;
    const id=part.dataset.userSection, head=under?.closest<HTMLElement>('.section-head');
    const target=under?.closest<HTMLElement>('[data-section-row=""]');
    if(target===row) return;
    const after=(node:HTMLElement)=>{const r=node.getBoundingClientRect();return p.y>=r.top+r.height/2;};
    if(channel) {
      if(!id&&part.dataset.key!=='') return;
      if(!id||head) return {node:head??part,cue:'rail-into',edit:{type:'move',channel,to:id??null,at:id?null:undefined}};
      if(!target?.dataset.channel) return;
      const below=after(target);
      return {node:target,cue:below?'rail-after':'rail-before',edit:{type:'move',channel,to:id,
        at:{channel:target.dataset.channel,side:below?'after':'before'}}};
    }
    if(!source||!id||source===id||!head) return;
    const below=after(head), visibleEnd=below&&part.getBoundingClientRect().bottom<=box.bottom;
    return {node:visibleEnd?part:head,cue:visibleEnd?'rail-after':below?'rail-into':'rail-before',
      edit:{type:'reorder',id:source,before:below?part.nextElementSibling?.getAttribute('data-user-section')??null:id}};
  }
  function mark(next?:Hit) {
    if(marker?.node===next?.node&&marker?.cue===next?.cue) return;
    marker?.node.classList.remove(marker.cue);marker=next;next?.node.classList.add(next.cue);
  }
  function aim() {
    frame=0;
    const box=port.getBoundingClientRect(), top=port.scrollTop;
    if(inside(point,box)) {
      const delta=point.y-box.top<32?-12:box.bottom-point.y<32?12:0;
      if(delta) port.scrollTop+=delta;
    }
    mark(hit(point,box));
    if(port.scrollTop!==top) frame=requestAnimationFrame(aim);
  }
  return {move(p:Point){point=p;position();if(!frame) frame=requestAnimationFrame(aim);},
    drop(p:Point){const next=hit(p,port.getBoundingClientRect());return next&&next.node===marker?.node&&next.cue===marker.cue?next.edit:undefined;},
    clear(){if(frame) cancelAnimationFrame(frame);mark();row.classList.remove('rail-source');lift.remove();}};
}
