# KaTeX 0.19.1

`katex.min.js`, `katex.min.css`, and `fonts/*.woff2` are unmodified files from
`dist/` in the npm package `katex@0.19.1`. The package's `LICENSE` covers the
code (MIT); `OFL.txt` records the font licenses and notices (SIL OFL 1.1).
We ship only WOFF2 fonts; the unchanged CSS lists WOFF and TTF as fallbacks.

To update, download the new npm package (`npm pack katex@VERSION`), verify the
archive against the registry's integrity value, and copy those same files and
the license. Check the font notices, regenerate `SHA256SUMS`, and update the
versioned asset paths in the server and page together. Never change bytes at
an existing versioned URL: browsers may keep them for a year.
