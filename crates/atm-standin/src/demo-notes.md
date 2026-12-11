---
title: Build notes
owner: Sample workshop
---

# Build notes

The sample builds passed. This paragraph was wrapped by hand so the notes
are easy to read in a terminal editor. In a document reader, it should flow
all the way across the available space rather than break here.

---

## What we checked

- Build the sample packages.
  - Check the short example first.
  - Check the other examples after it.
- Open the report and check the totals.

3. Unpack the sample archive.
4. Compare the totals.

- [x] Run the sample builds.
- [ ] Record the next run.

### Batch totals

| Workshop station | Notes from the sample run | Fixture set and compiler profile | Successful checks |
| --- | --- | --- | ---: |
| Woodshop | Rebuilt from a clean workbench | Pine, maple and birch — debug and release | 128 |
| Print room | Reused the previous sample archive | Black, cyan and indigo — debug and release | 94 |

```sh
printf '%s\n' 'Every workshop station reports one result per example, with enough output here to show horizontal scrolling on a narrow screen.'
```

> Keep the first successful run in the log.
> Compare it with the second before changing a fixture.

See the [sample handbook](https://example.test/workshop/handbook) or look up
https://example.test/workshop/an-intentionally-unbroken-reference-for-checking-that-long-addresses-wrap-in-a-narrow-document-pane.

![Workshop badge](https://example.test/workshop/badge.png)

<aside>Raw HTML is shown as text.</aside>

### A quick calculation

Square the side length $x$ to get the area $x^2$.

$$
\begin{aligned}
(a+b)^2 &= (a+b)(a+b) \\
        &= a^2+2ab+b^2
\end{aligned}
$$

In this file, \(x^2\) is not a math delimiter.

\begin{align}
a &= b \\
  &= c
\end{align}
