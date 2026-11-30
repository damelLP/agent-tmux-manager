import { expect,it } from 'vitest';
import { zoom } from '../src/photo-zoom.ts';

const fit={x:0,y:0,scale:1}, at=(x:number,y:number,d=1)=>({x,y,d});
it('keeps the starting image point under the moving midpoint, even from a previous pan',()=>{
  expect(zoom({x:14,y:30,scale:2},at(-26,60,50),at(-10,75,75),300,400,300,400)).toEqual({x:50,y:30,scale:3});
});
it('caps both ends before anchoring and handles coincident contacts',()=>{
  expect(zoom(fit,at(10,10,0),at(20,60,20),300,300,300,300)).toEqual({scale:4,x:-20,y:20});
  expect(zoom(fit,at(0,0,20),at(2,4,0),300,300,300,300)).toEqual(fit);
});
it.each([[320,100,320,600,160,0],[100,320,600,320,0,160]])('bounds each axis without sliding a fitting image (%i × %i)',(w,h,sw,sh,x,y)=>{
  for(const sign of [1,-1]) {
    const frame=zoom(fit,at(0,0),at(sign*900,sign*900,2),w,h,sw,sh);
    expect(frame.scale).toBe(2);expect(frame.x===sign*x&&frame.y===sign*y).toBe(true);
  }
});
