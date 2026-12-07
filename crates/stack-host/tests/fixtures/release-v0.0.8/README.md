# A release's manifest and sums

`manifest.json` and `SHA256SUMS` of a tagged distribution release: luminescent-lakehouse
v0.0.8, as GitHub serves them (`gh release download v0.0.8 --repo
open-lakehouse/luminescent-lakehouse -p manifest.json -p SHA256SUMS`; byte-identical, checked
2026-12-07). Only those two assets: the release client fetches nothing else to plan.

`olai_stack_host::testing::release_fixture()` serves them (under a neutral repository name), so
no test reaches the network. The other assets `SHA256SUMS` lists aren't here.
