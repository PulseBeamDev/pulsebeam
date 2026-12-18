# Dataplane review

* Check identity scope against [naming](../../design/naming.md), service migration and synchronization against [ownership](../../design/service-ownership.md), and subscriber grants against [routing](../../design/routing.md).
* Justify narrow `clippy.toml` exceptions at the use site against ownership and cache-coherence constraints.
