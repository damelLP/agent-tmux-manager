export type Contact = {x:number;y:number;d:number};
type Frame = {x:number;y:number;scale:number};

// All positions are relative to the stage center, in CSS pixels. Clamp scale
// first so even a saturated pinch can still follow its moving midpoint.
export function zoom(frame:Frame,start:Contact,end:Contact,w:number,h:number,sw:number,sh:number):Frame {
  const scale=Math.min(4,Math.max(1,frame.scale*end.d/Math.max(1,start.d)));
  const axis=(t:number,a:number,b:number,size:number,stage:number)=>{
    const bound=Math.max(0,(size*scale-stage)/2);
    return Math.min(bound,Math.max(-bound,b-(a-t)*scale/frame.scale));
  };
  return {scale,x:axis(frame.x,start.x,end.x,w,sw),y:axis(frame.y,start.y,end.y,h,sh)};
}
