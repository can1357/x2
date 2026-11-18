# 0118 — pyexpat's allocation tracker measures x2's parser storage

## Context

libexpat 2.7.2 added an allocation tracker: every `malloc`/`realloc` of a root parser and its
child parsers goes through `expat_heap_increase_tolerable`, which refuses an allocation once
the bytes allocated reach the activation threshold (64 MiB by default) and exceed the maximum
amplification (100 by default) times the input bytes the parser has read
(`m_accounting.countBytesDirect`). A refused allocation fails the parse with
`XML_ERROR_NO_MEMORY` (`out of memory: line L, column C`). Python 3.15 exposes the settings as
`xmlparser.SetAllocTrackerActivationThreshold(n)` and
`xmlparser.SetAllocTrackerMaximumAmplification(f)` (root parsers only); `test_pyexpat`'s
`MemoryProtectionTest` sets a tiny threshold and factor 1.0 and expects `out of memory`, and
a threshold of 100,000 bytes or a factor of 10⁴ and expects the same documents to parse.

x2's expat is a Rust re-implementation (`builtins/src/stdlib/pyexpat/`): it has no
`malloc` calls to count. Its memory is the input it holds (the raw bytes not yet consumed,
the decoded characters, their byte offsets) and the text entity references expand to; the
DTD and the event queue hold what came from that input.

## Decision

- The tracker measures x2's own storage. Before each parsing step, `Core::check_allocation`
  takes the capacity of the raw byte buffer, the undecided head, the decoded characters
  (4 bytes each) and their offsets (8 bytes each), plus the bytes every entity expansion has
  produced (`indirect`, also used by the billion-laughs protection). Once that total reaches
  the activation threshold, it may be at most the maximum amplification times the bytes fed
  to the parser, else the step fails with `XML_ERROR_NO_MEMORY` at the current position.
- The defaults are libexpat's (64 MiB, 100.0). The setters validate as CPython does and store
  the values on the parser; child parsers keep the defaults (CPython refuses the setters on
  them; libexpat charges their allocations to the root).

## Consequences

- The limits mean the same thing (memory held per input byte) and the oracle's tests pass, but
  the exact point of failure differs: libexpat fails at the first allocation over the limit
  (often at line 1, column 0, when the factor is 1.0 and no input was counted yet), x2 at the
  step where its storage first exceeds it. A factor between about 15 and 30 can reject input
  in x2 that libexpat accepts, because a decoded character costs x2 12 bytes; no default or
  test uses such factors.
- Expanded entity text counts cumulatively (libexpat frees its expansion buffers), so a
  document with very many entity references reaches the threshold sooner than in libexpat;
  the billion-laughs protection (8 MiB, factor 100 over direct plus indirect bytes) rejects
  such input first.
- Children of an external entity parser are not charged to the root.
