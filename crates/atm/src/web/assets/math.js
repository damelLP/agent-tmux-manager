// The server marks formulas using the same Markdown parser as the terminal.
const sourceOf = new WeakMap();
let requested = false, warm = false, afterLoad;

function warmFonts() {
  for (const face of document.fonts) {
    if (face.family.includes('KaTeX')) face.load().catch(() => {});
  }
}

function loadKaTeX() {
  if (requested) return;
  requested = true;
  const script = document.createElement('script');
  script.src = '/katex-0.19.1/katex.min.js';
  script.addEventListener('load', () => {
    const draw = afterLoad;
    afterLoad = undefined;
    draw?.();
    if (warm) warmFonts();
  }, { once: true });
  script.addEventListener('error', () => {
    script.remove();
    requested = false;
    afterLoad = undefined;
  }, { once: true });
  document.head.append(script);
}

// Give the page time to start, then fill the cache even if no maths is visible yet.
setTimeout(() => {
  warm = true;
  if (window.katex) warmFonts();
  else loadKaTeX();
}, 2000);

// Keep the actual nodes, including failed renders, while their message stays in view.
// Save horizontal scroll before moving a display formula into the inert template.
export function keepMath(rows, next) {
  if (!next.querySelector('.math')) return;
  const previous = new Map([...rows.querySelectorAll('.msg')].map(row => [row.dataset.msg, row]));
  const scrolls = [];
  for (const row of next.querySelectorAll('.msg')) {
    const ready = previous.get(row.dataset.msg)?.querySelectorAll('.math');
    row.querySelectorAll('.math').forEach((el, i) => {
      const old = ready?.[i];
      if (!old || sourceOf.get(old) !== el.textContent) return;
      if (old.scrollLeft) scrolls.push([old, old.scrollLeft]);
      el.replaceWith(old);
    });
  }
  return () => { for (const [el, left] of scrolls) el.scrollLeft = left; };
}

export function typesetMath(rows, preserveScroll) {
  const pending = [...rows.querySelectorAll('.math')].filter(el => !sourceOf.has(el));
  if (!pending.length) return;
  if (!window.katex) {
    afterLoad = () => preserveScroll(() => typesetMath(rows, preserveScroll));
    loadKaTeX();
    return;
  }
  for (const el of pending) {
    const source = el.textContent;
    const trimmed = source.trim();
    const edge = trimmed.startsWith('\\') || trimmed.startsWith('$$') ? 2 : 1;
    const tex = trimmed.startsWith('\\begin{') ? source : trimmed.slice(edge, -edge);
    // KaTeX clears its target before parsing. A failed render must not touch the source.
    const rendered = el.cloneNode(false);
    try {
      window.katex.render(tex, rendered, {
        displayMode: el.classList.contains('display'),
        throwOnError: true,
        output: 'htmlAndMathml',
        trust: false,
        strict: 'ignore',
      });
      rendered.classList.add('typeset');
      sourceOf.set(rendered, source);
      el.replaceWith(rendered);
    } catch {
      sourceOf.set(el, source);
    }
  }
}
