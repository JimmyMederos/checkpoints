# Published SHA-mbles detector fixtures

Copied unchanged from the sha1-checked 0.10.0 published archive (MIT OR Apache-2.0),
upstream RustCrypto/hashes commit e766aecfe34f29a5628fa9047775b2eb8e713aa9,
`sha1-checked/tests/data`. Original attack: https://sha-mbles.github.io/.
These are detector inputs, not colliding Git objects. Their shared ordinary
SHA-1 is `8ac60ba76f1999a1ab70223f225aefdc78d4ddc0`.

SHA-256 receipts:

- `sha-mbles-1.bin`: `3ead211681cec93d265c8ac123dd062e105408cebf82fa6e2b126f4f40bcb88c`
- `sha-mbles-2.bin`: `208feafe1c6a95c73f662514ac48761f25e1f3b74922521a98d9ce287f4a2197`

## Additional sha1dc qualification inputs

The 320-byte SHAttered prefixes and 128-byte reduced-round input come from
`srijs/sha1dc` tag0.1.5, exact VCS426b4af (MIT OR Apache-2.0), `tests/data`.
Both prefix inputs are distinct and have the same ordinary SHA-1
`f92d74e3874587aaf443d1db961d4e26dde13e9c` (independent Python hashlib check).
These prefixes contain the collision blocks; they are neither full PDFs nor
colliding Git objects. The reduced-round input is not a full SHA-1 attack:
production defaults must accept its ordinary digest
`a56374e1cf4c3746499bc7c0acb39498ad2ee185`. Only the test-only upstream builder
option enables reduced-round detection.

SHA-256 receipts (copied bytes checked independently of the detector):

- `shattered-1-prefix.bin` (first320bytes): `cac8644dba1a9aef70cc268f3794036a2be5b5107109ad742247858fd1a36990`; full source PDF SHA256 `2bb787a73e37352f92383abe7e2902936d1059ad9f1ba6daaa9c1e58ee6970d0`.
- `shattered-2-prefix.bin` (first320bytes): `842a2c7d2f85b25998d5e43fcced0ba3ca570ee0d36bedb23a815d79e614f646`; full source PDF SHA256 `d4488775d29bdef7993367d541064dbdda50d383f89f0aa13a6ff2e0894ba5ff`.
- `sha1_reducedsha_coll.bin` (128bytes): `f238052907fa3ce28e550806a61f30a73b3394185e63c290439053bef45b3216`.
