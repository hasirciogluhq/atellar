# Changelog

## [2.1.0](https://github.com/hasirciogluhq/atellar/compare/v2.0.1...v2.1.0) (2026-12-26)


### Features

* the operator commands install with Homebrew ([a79dfb7](https://github.com/hasirciogluhq/atellar/commit/a79dfb7b7d9d8646fde560c085f66f1b555a84a3))

## [2.0.1](https://github.com/hasirciogluhq/atellar/compare/v2.0.0...v2.0.1) (2026-12-25)


### Bug Fixes

* **agent:** containers in gVisor keep their addresses, so others can connect to them ([2f77235](https://github.com/hasirciogluhq/atellar/commit/2f772354ea86065f477694a5d5e6d8405396a265))
* **nft:** a container that runs without the socket hooks reaches itself through its Service ([f7a5027](https://github.com/hasirciogluhq/atellar/commit/f7a5027fb7926a6db0c2ccb7200af6e11ce8c0da))

## 2.0.0 (2026-12-25)


### ⚠ BREAKING CHANGES

* remove the Go, C and TypeScript code

### Features

* a silent node is out of the traffic in seconds and replaced after its lease, first crashes restart at once ([47b1ecc](https://github.com/hasirciogluhq/atellar/commit/47b1ecc955b184dcc9c6bca0ac6ed9f0caeb9d6b))
* **agent,runtime:** logs of deleted containers go, a full disk stops no container, out of memory ends all of it ([5c5ae0a](https://github.com/hasirciogluhq/atellar/commit/5c5ae0a05060c24e03dcb8c88181d6e34e7f3a5b))
* **agent:** a container is ready as soon as its probe first succeeds ([c26c5dd](https://github.com/hasirciogluhq/atellar/commit/c26c5dd300f9cf900edbef1ecffc0c4028602605))
* **agent:** a node opens the public ports of its containers ([8afa1f9](https://github.com/hasirciogluhq/atellar/commit/8afa1f97b8dd98e23b00990eb81df6a6e0f335a6))
* **agent:** AccessGrants open containers of the node, checked for every packet ([2a8cc79](https://github.com/hasirciogluhq/atellar/commit/2a8cc797b012170eccc847524e73a7578c3dc4f9))
* **agent:** port the node agent, one task per container ([04ad664](https://github.com/hasirciogluhq/atellar/commit/04ad6642886c9234ef31f747e991c80affad212c))
* **agent:** the node's network is set right as soon as somebody changes it ([dd5cda2](https://github.com/hasirciogluhq/atellar/commit/dd5cda2c46616f8b0d75fecf332a5ce87f8883c3))
* **api:** custom kinds and objects, owners, workload roles, Config and Secret versions ([93019c9](https://github.com/hasirciogluhq/atellar/commit/93019c99e0eca26858194819a7f31e93074ae588))
* **api:** ingress hosts, rules, certificates, limits and backend options ([b0314bf](https://github.com/hasirciogluhq/atellar/commit/b0314bf04bf5fc6fe33a26202f89a2008b34fc34))
* **api:** public ports of containers and who may open them ([a2b2df2](https://github.com/hasirciogluhq/atellar/commit/a2b2df2c569492e84fed3b6368028ab4b499adf0))
* **auth:** port credentials, scopes, tokens and authentication ([bcb64d8](https://github.com/hasirciogluhq/atellar/commit/bcb64d8d66bd59272b153d9aadb85dc753ceba90))
* **backbone:** port the WireGuard backbone ([377c404](https://github.com/hasirciogluhq/atellar/commit/377c4046cc2571b8e5220d5c87da89f077ce2af6))
* **cli:** agent join and run, test the operator flow with a real Hub and Manager ([db593d2](https://github.com/hasirciogluhq/atellar/commit/db593d2061c4edda9f63fdb3763d014f82a4861c))
* **cli:** custom kinds and objects, versions of Configs and Secrets ([45e6e2c](https://github.com/hasirciogluhq/atellar/commit/45e6e2c633d3a121ea73b5e43865264e45661073))
* **cli:** Ingress options ([019d854](https://github.com/hasirciogluhq/atellar/commit/019d85483ff8bc862b1375abb3f0706512746afa))
* **cli:** port the operator CLI, role commands and API client ([d6c1a24](https://github.com/hasirciogluhq/atellar/commit/d6c1a248d4762a5ea3d088d5d9f8f42e432466db))
* **cli:** public ports, and which of them a namespace may open ([d3c431c](https://github.com/hasirciogluhq/atellar/commit/d3c431c0538bb181651620c6157a29c9bb861715))
* **cron:** port cron schedules ([bb7f87d](https://github.com/hasirciogluhq/atellar/commit/bb7f87d168be53aeff012a11e4b939883350e93d))
* **datapath:** port the eBPF data plane and its loader to Rust ([89563a4](https://github.com/hasirciogluhq/atellar/commit/89563a41a78700790d61302a112147ca937ceaa1))
* **dns:** names of granted Services exist for their sources only ([8557736](https://github.com/hasirciogluhq/atellar/commit/85577366c1721cf688e4e29282f5e6b294969e9f))
* **dns:** port the namespace-aware DNS server ([41ac3f2](https://github.com/hasirciogluhq/atellar/commit/41ac3f23487fe4b91bab7497f8108b4672ffa657))
* **e2e:** port the end-to-end topologies and checks to Rust ([3354962](https://github.com/hasirciogluhq/atellar/commit/335496272498412318a351289a970fd3d40bb39d))
* **endpoint:** port domains, containers and network namespaces ([1a8a614](https://github.com/hasirciogluhq/atellar/commit/1a8a6141ead8e4dc14eaadfe87ef187d6e8fba54))
* **endpoint:** share the rtnetlink handle with the backbone ([c8afde6](https://github.com/hasirciogluhq/atellar/commit/c8afde6e3f703fa6564ac7092d7cd6be5d8aae8d))
* **host:** port service installation ([c736ca7](https://github.com/hasirciogluhq/atellar/commit/c736ca7570af66ce08bc39fa467814b905f171ca))
* **hub:** a rollout that fails returns to the last revision that worked ([13b28bc](https://github.com/hasirciogluhq/atellar/commit/13b28bcebab624c989ec8f9500396b1c9eb83b9b))
* **hub:** AccessGrant opens Services of a Private namespace to a Default one ([2dbcdb9](https://github.com/hasirciogluhq/atellar/commit/2dbcdb91932426f778cf7df3c49a59e0c6995c6b))
* **hub:** an administrator decides which public ports a namespace opens ([6e6f855](https://github.com/hasirciogluhq/atellar/commit/6e6f855832fcba1476c48847f5ca3cebbbce85c2))
* **hub:** custom kinds, templates, owners, Config and Secret versions, workload identities ([62cf41a](https://github.com/hasirciogluhq/atellar/commit/62cf41a8c6b9576ec83f66ff434d521e22663593))
* **hub:** port the Hub and start it from the CLI ([16fb05e](https://github.com/hasirciogluhq/atellar/commit/16fb05ec2c42727b2a4b1c1ebb63e3130bee5fa3))
* **hub:** validate Ingress options and check own certificates ([b3cb233](https://github.com/hasirciogluhq/atellar/commit/b3cb233c92911ef44c88bcec7825c4fad6652fb9))
* **ingress:** port the edge proxy ([2c33f54](https://github.com/hasirciogluhq/atellar/commit/2c33f546e2b0fac38f22dcf16e9b6565fdd47687))
* **ingress:** rules, own certificates, passthrough, h2c and https backends, limits, metrics ([3a7e034](https://github.com/hasirciogluhq/atellar/commit/3a7e034bb1cf4cde4ba621de4287a63154267a2a))
* **ipam:** port address blocks and allocations ([7ae649a](https://github.com/hasirciogluhq/atellar/commit/7ae649aa50365f1a7983af3308b060e78fd87bb9))
* **manager,scheduler:** containers with public ports run on public nodes with free ports ([d2ef1f2](https://github.com/hasirciogluhq/atellar/commit/d2ef1f2e52bd656e77e12fa7599a68a00d9a2313))
* **manager:** AccessGrants give Private containers an alias and open them to their sources ([e96c018](https://github.com/hasirciogluhq/atellar/commit/e96c0189920d54265d5e0c4e24ab774181f36f52))
* **manager:** credentials for containers with a role, rollouts of changed env values ([164b674](https://github.com/hasirciogluhq/atellar/commit/164b6748e2cd44773e7160cf6901e35976905e3d))
* **manager:** port the Manager and start it from the CLI ([5e30a13](https://github.com/hasirciogluhq/atellar/commit/5e30a13d01ab806d7101448756f7de5b5f3bc41f))
* **manager:** rollouts wait until new containers settle, and stop when they fail ([d0d72fc](https://github.com/hasirciogluhq/atellar/commit/d0d72fc710157c486dbc411b63c92b95048ab28c))
* **manager:** routes, options and certificates of built-in Ingresses ([000dafa](https://github.com/hasirciogluhq/atellar/commit/000dafaef68778520ee04e3c9737b839b4b0f7fe))
* **nft:** connections to public ports end with their container ([a5bf36c](https://github.com/hasirciogluhq/atellar/commit/a5bf36cf3a199b4cce4f35d3112f315bcca976da))
* **nft:** grants lead from the Default domain into another one ([c51bc76](https://github.com/hasirciogluhq/atellar/commit/c51bc768b46cb37e04afb2e67d2aa95c63e512ea))
* **nft:** port the nftables table over netlink ([d27f1d4](https://github.com/hasirciogluhq/atellar/commit/d27f1d4d12f062d8e6724e1a26a8c06e7a9945d7))
* **nft:** public ports lead from the node's addresses to a container ([ffb0f6a](https://github.com/hasirciogluhq/atellar/commit/ffb0f6af06f8d2bdad5dd081402334008c78e7d6))
* **operator:** SDK for operators in Rust ([fa9a3a8](https://github.com/hasirciogluhq/atellar/commit/fa9a3a8907a6852f1895784549125a74b88f8f17))
* **origin:** port the ingress tunnel ([7ef4130](https://github.com/hasirciogluhq/atellar/commit/7ef413039e3d826b0547f549f8711b3ab69f60ed))
* **pki:** port the CA, CA pinning and TLS setup ([539376a](https://github.com/hasirciogluhq/atellar/commit/539376a7dab2fa3b2da228b512a5ed3e7c7ec2c1))
* **policy:** port the NetworkPolicy compiler ([ac8df97](https://github.com/hasirciogluhq/atellar/commit/ac8df97590bef4cfefb3629bde765ee352b95730))
* **policy:** Private containers can be peers by their alias ([23a8fce](https://github.com/hasirciogluhq/atellar/commit/23a8fce9a85033b7003f067e304b08bbeaf0f8ff))
* **runtime:** port the containerd runtime ([41908fc](https://github.com/hasirciogluhq/atellar/commit/41908fc12d1ff130590653317f815dc03ac49a05))
* **scheduler:** port node selection ([df5644b](https://github.com/hasirciogluhq/atellar/commit/df5644bf4a2a8a70ffd421be8b14b932abc3f8b0))
* start the Rust workspace ([5a96434](https://github.com/hasirciogluhq/atellar/commit/5a964347b134b028e9a77c3ba231c6d86595e9de))
* **store:** memory and PostgreSQL stores with a conformance suite ([5fd89d3](https://github.com/hasirciogluhq/atellar/commit/5fd89d3b1942415258ab212501659b8e1978a63b))
* **store:** turn store errors into API errors ([500db42](https://github.com/hasirciogluhq/atellar/commit/500db42ded8653e9383bdf2491a09d44cbdfb9bc))
* **stream,pki,topology:** share resources between feeds, listen on every address, name the probe prefix ([4b7a7b9](https://github.com/hasirciogluhq/atellar/commit/4b7a7b939053a266d90db848d3549453b045de3b))
* **stream:** follow Managers and link system workloads ([2b4c147](https://github.com/hasirciogluhq/atellar/commit/2b4c1479cacd0d2aeffdea0c783e12cfec0420cd))
* **topology:** port segments, path planning and relay assignment ([58ea107](https://github.com/hasirciogluhq/atellar/commit/58ea10707e73c83a9e728380b0776c48dad7acda))


### Bug Fixes

* **agent,runtime:** an unhealthy container restarts even when containerd loses the event of its exit ([26411df](https://github.com/hasirciogluhq/atellar/commit/26411df2c335c74303e38f123c752fa947ebce53))
* **agent:** go on relaying at the start, not when the Manager is back ([2c9d495](https://github.com/hasirciogluhq/atellar/commit/2c9d4953dd9184c9aa6c54e36fbbefde8859370d))
* **agent:** report the health of the peers first on a new stream ([638fe31](https://github.com/hasirciogluhq/atellar/commit/638fe31f8b6b4c0385d7230427d1dfef54f71d52))
* **agent:** the network answers its peers ([8ad8019](https://github.com/hasirciogluhq/atellar/commit/8ad80190e86988b4ab709bf2ffa865f8f0b37738))
* **agent:** the network compiles, format ([8f29c7b](https://github.com/hasirciogluhq/atellar/commit/8f29c7b2f2a684be43d8f2bd7a894f1f49f6558b))
* **cli:** build on macOS ([563ffe0](https://github.com/hasirciogluhq/atellar/commit/563ffe0f5cc462f1f20c7ffe611a23d7c5be8d9e))
* **datapath:** detach the programs of an interface at once ([38bc908](https://github.com/hasirciogluhq/atellar/commit/38bc908d10eaa3ada825d607cc81ff8b95411847))
* **dns:** one container cannot use up the sockets of the node's DNS server ([69206f4](https://github.com/hasirciogluhq/atellar/commit/69206f437f1542ae63575f2e8d9f299d61cec03e))
* **e2e:** install the Rust build tools of the image the way they are published ([56a2e93](https://github.com/hasirciogluhq/atellar/commit/56a2e9317b7d944ea36dc8d605159e48497e9313))
* **hub,manager:** join calls, which need no credential, take 64 KiB instead of 64 MiB ([5d65cc8](https://github.com/hasirciogluhq/atellar/commit/5d65cc8c40c5b0c71d6a7df973273553911879b0))
* **hub:** a create request ID belongs to its caller ([e297d2e](https://github.com/hasirciogluhq/atellar/commit/e297d2e750710713e1621207d579b931032886fd))
* **hub:** no AccessGrant outlives the namespace it lets in ([ba3d972](https://github.com/hasirciogluhq/atellar/commit/ba3d972e9cbd0af5b5e867ad411665b9c590d402))
* **hub:** nobody hands out more rights than they have, revoked callers lose their streams, hosts belong to one namespace ([42b6523](https://github.com/hasirciogluhq/atellar/commit/42b65231d087acd3aa62a0a3cbdeb23a602e32ec))
* **hub:** refuse negative and absurd resources and container counts ([7ca1b18](https://github.com/hasirciogluhq/atellar/commit/7ca1b188473f285d1a46d7dbd5f9d6bf0ac5562a))
* **hub:** remove an unused import ([de15e94](https://github.com/hasirciogluhq/atellar/commit/de15e946571ce413ff237a6d954a51af9140f47f))
* **hub:** updates without a version do not conflict with other writes ([0ea9b13](https://github.com/hasirciogluhq/atellar/commit/0ea9b132a36b2c12fc8e00a9050471c736f643d8))
* **ingress:** no way around the options of a route by dot segments, h2c upgrades or claimed headers ([34c7f17](https://github.com/hasirciogluhq/atellar/commit/34c7f17d75fcf5a39e3d4a44af1a666fa9d5b539))
* **manager,topology:** a restarted Manager keeps the paths instead of punching and probing anew ([4e41187](https://github.com/hasirciogluhq/atellar/commit/4e41187d0f0564eecaf86a811c92d8a2d51a81a6))
* **manager:** a node can no longer invent containers to get Secrets, identities or addresses ([987bf06](https://github.com/hasirciogluhq/atellar/commit/987bf0688375275b94176cc0c58f01f8169f5cbd))
* **manager:** the feeds compile, update the lock file ([90c2e87](https://github.com/hasirciogluhq/atellar/commit/90c2e877b8c6333048651dbcfe30a301ab35cf6e))
* **nft:** containers reach only the DNS server on their node ([79df991](https://github.com/hasirciogluhq/atellar/commit/79df991e76164cdef4b787994101245659a1e9a4))
* **pki:** accept certificates with extensions rustls does not know ([434fad7](https://github.com/hasirciogluhq/atellar/commit/434fad7e404972271bd4eae487ae59c11a797670))
* **pki:** generate P-256 keys like the Go code ([9df34f4](https://github.com/hasirciogluhq/atellar/commit/9df34f46d1b7d8207c456d19646f715a633123d4))
* **runtime:** list containers whose process has just exited ([60205c1](https://github.com/hasirciogluhq/atellar/commit/60205c1ab3a6091e9d6d03255ba5cbf4c42867c5))
* **runtime:** no io_uring in containers ([ba51cdb](https://github.com/hasirciogluhq/atellar/commit/ba51cdb688fae8c6b2c1e305090968fe1fc6cb86))
* **runtime:** take back an unfinished change of the event watcher ([41072fa](https://github.com/hasirciogluhq/atellar/commit/41072fa4bd4285758d019e3e42ee6f5159e1fe6b))
* **scheduler:** take labels as API messages hold them ([bbf2ce2](https://github.com/hasirciogluhq/atellar/commit/bbf2ce28c34c3e2ecf5fe4d3da288e963ebb9251))
* **store:** apply the migration of AccessGrants on PostgreSQL ([254d8d2](https://github.com/hasirciogluhq/atellar/commit/254d8d25168002a14f78814b3f2fcc5287c149fa))
* the tests of the liveness and the origin build ([c2c3486](https://github.com/hasirciogluhq/atellar/commit/c2c348602e74b34a9d8fa65ce846d93ba9169a71))
* **topology:** paths that stay up report their health every 30 s, not in an endless loop with the Hub ([4a38b37](https://github.com/hasirciogluhq/atellar/commit/4a38b37992cb37be3aeece8f12e1f4893f72e8a5))
* **topology:** plans settle while the Hub is behind ([0d8ac67](https://github.com/hasirciogluhq/atellar/commit/0d8ac67134519e7fc916b276828918027c1a0c2f))


### Code Refactoring

* remove the Go, C and TypeScript code ([c0dc3df](https://github.com/hasirciogluhq/atellar/commit/c0dc3dfe54c93c5e96f423fff1f4838558dfd7fe))
