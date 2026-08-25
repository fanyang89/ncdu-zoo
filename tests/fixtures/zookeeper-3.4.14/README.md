# Apache ZooKeeper 3.4.14 fixtures

These files come from Apache ZooKeeper commit
`4c25d480e66aadd371de8bd2fd8da255ac140bcf` and are licensed under the
Apache License 2.0:

- `version-2/snapshot.0` is the empty snapshot from
  `zookeeper-server/src/test/resources/data/buffersize/create/version-2/`.
- `version-2/log.1` contains a transaction that creates a 5,000-byte znode
  after that snapshot.

Upstream URLs:

```text
https://raw.githubusercontent.com/apache/zookeeper/4c25d480e66aadd371de8bd2fd8da255ac140bcf/zookeeper-server/src/test/resources/data/buffersize/create/version-2/snapshot.0
https://raw.githubusercontent.com/apache/zookeeper/4c25d480e66aadd371de8bd2fd8da255ac140bcf/zookeeper-server/src/test/resources/data/buffersize/create/version-2/log.1
```

SHA-256:

```text
0075b182f069b0312168c33e46de2763453c507f2224c06c277a89c9f1b24950  snapshot.0
96861249af303209e6863a83f1837a91358c7658c595a3c70da5eeaca46eb202  log.1
```
