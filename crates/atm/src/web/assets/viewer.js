// A picture has one place in browser history. The caller owns that step; this module owns gestures.
export function pictureViewer(viewer, { icon, close, turn }) {
  const frame = () => viewer.querySelector('.frame');
  const picture = () => viewer.querySelector('.pic');
  const bound = (n, lo, hi) => Math.max(lo, Math.min(hi, n));
  const at = new Map();
  let scale = 1, x = 0, y = 0, from, many = false, tap = -Infinity, shown;

  function show(item, index, total) {
    if (item?.key !== shown) {
      shown = item?.key;
      viewer.hidden = !item;
      viewer.replaceChildren();
      at.clear();
      tap = -Infinity;
      if (!item) return;
      viewer.innerHTML = `<header><button type="button" class="icon" data-view="close" title="Close" aria-label="Close">${icon('x')}</button><p></p><span></span></header>
        <button type="button" class="icon side prev" data-view="prev" title="Previous" aria-label="Previous">${icon('back')}</button>
        <button type="button" class="icon side next" data-view="next" title="Next" aria-label="Next">${icon('fwd')}</button>
        <div class="frame"><div class="pic"><img alt="" draggable="false"></div></div>`;
      viewer.querySelector('header p').textContent = item.label;
      const image = viewer.querySelector('img');
      image.alt = item.label;
      image.src = item.url;
      place(1, 0, 0);
    }
    if (!item) return;
    viewer.querySelector('header span').textContent = `${index + 1} / ${total}`;
    viewer.querySelector('.prev').disabled = index === 0;
    viewer.querySelector('.next').disabled = index + 1 === total;
  }
  function place(s, px, py, ease = false) {
    const f = frame(), pic = picture();
    if (!pic) return;
    scale = bound(s, 1, 6);
    x = bound(px, f.clientWidth * (1 - scale), 0);
    y = bound(py, f.clientHeight * (1 - scale), 0);
    f.classList.toggle('in', scale > 1);
    pic.classList.toggle('ease', ease);
    pic.style.transform = `translate(${x}px, ${y}px) scale(${scale})`;
  }
  function zoomAt(s, px, py, ease) {
    const k = bound(s, 1, 6) / scale;
    place(scale * k, px - (px - x) * k, py - (py - y) * k, ease);
  }
  function rest() {
    from = { scale, x, y, points: [...at.values()].map(p => ({ ...p })), moved: false };
  }
  viewer.addEventListener('pointerdown', e => {
    if (!e.target.closest('.frame')) return;
    e.preventDefault();
    try { frame().setPointerCapture(e.pointerId); } catch (_) { /* synthetic pointer */ }
    if (!at.size) many = false;
    at.set(e.pointerId, { x: e.clientX, y: e.clientY });
    if (at.size > 1) many = true;
    rest();
  });
  viewer.addEventListener('pointermove', e => {
    const p = at.get(e.pointerId);
    if (!p) return;
    p.x = e.clientX; p.y = e.clientY;
    const points = [...at.values()], rect = frame().getBoundingClientRect();
    if (points.length > 1) {
      const far = q => Math.hypot(q[0].x - q[1].x, q[0].y - q[1].y) || 1;
      const mid = q => ({ x: (q[0].x + q[1].x) / 2 - rect.left, y: (q[0].y + q[1].y) / 2 - rect.top });
      const k = bound(from.scale * far(points) / far(from.points), 1, 6) / from.scale;
      const m0 = mid(from.points), m1 = mid(points);
      return place(from.scale * k, m1.x - (m0.x - from.x) * k, m1.y - (m0.y - from.y) * k);
    }
    const dx = p.x - from.points[0].x, dy = p.y - from.points[0].y;
    if (Math.hypot(dx, dy) > 8) from.moved = true;
    if (!from.moved) return;
    if (scale > 1) return place(from.scale, from.x + dx, from.y + dy);
    if (many) return;
    const pic = picture();
    pic.classList.remove('ease');
    pic.style.transform = Math.abs(dx) > Math.abs(dy) ? `translate(${dx}px, 0)` : `translate(0, ${Math.max(0, dy)}px)`;
  });
  function lift(e) {
    const p = at.get(e.pointerId);
    if (!p) return;
    at.delete(e.pointerId);
    if (at.size) return rest();
    if (many || e.type !== 'pointerup') return place(scale, x, y, true);
    const dx = p.x - from.points[0].x, dy = p.y - from.points[0].y, r = frame().getBoundingClientRect();
    if (!from.moved) {
      const t = performance.now();
      if (t - tap > 320) { tap = t; return; }
      tap = -Infinity;
      return scale > 1 ? place(1, 0, 0, true) : zoomAt(2.5, p.x - r.left, p.y - r.top, true);
    }
    if (scale > 1) return;
    if (Math.abs(dx) > Math.abs(dy) && Math.abs(dx) > 60) go(dx < 0 ? 1 : -1);
    else if (dy > Math.abs(dx) && dy > 90) close();
    else place(1, 0, 0, true);
  }
  function go(by) { if (!turn(by)) place(1, 0, 0, true); }
  viewer.addEventListener('pointerup', lift);
  viewer.addEventListener('pointercancel', lift);
  viewer.addEventListener('wheel', e => {
    if (!frame()) return;
    e.preventDefault();
    const r = frame().getBoundingClientRect();
    zoomAt(scale * Math.exp(-e.deltaY * 0.002), e.clientX - r.left, e.clientY - r.top);
  }, { passive: false });
  viewer.addEventListener('click', e => {
    const op = e.target.closest('[data-view]')?.dataset.view;
    if (op === 'close') close();
    if (op === 'prev') go(-1);
    if (op === 'next') go(1);
  });
  return { show, go };
}
