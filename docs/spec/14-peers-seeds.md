<!-- 3.14 — verbatim from docs/PLAN.md §3.14 (P0-01 bootstrap split). -->
<!-- When this spec and Raptoreum Core (develop@458a069) disagree, Core wins; -->
<!-- record differences in docs/spec/ERRATA.md. -->

### 3.14 Peers and seeds

Peer sources, in order of preference: cached good peers → smartnode list service addresses (every
smartnode serves bloom) → curated seed list shipped in the binary (`xtask gen-seeds`) → DNS seed →
`getaddr` gossip. Never fewer than 2 distinct /16 networks among outbound peers.
