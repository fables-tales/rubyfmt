# Signatures

Detached GPG signatures for this repository's history. They are stored as ordinary files,
so no commit or tag has been rewritten to add them. `script/sign_history` creates them and
`script/sign_history --verify` checks them.

- `commits/<sha>.asc`: one for every commit on `trunk`. It signs the raw commit object, the
  output of `git cat-file commit <sha>`.
- `tags/<name>.asc`: one for every tag. It signs this three-line statement, which binds the
  tag name to the exact object it points at:

  ```
  tag <name>
  object <git rev-parse refs/tags/<name>>
  commit <git rev-parse refs/tags/<name>^{commit}>
  ```

- `keys/<fingerprint>.asc`: the signers' public keys.

Each `.asc` file has a short header (`Signer`, `Key` fingerprint, `Object`, `Payload`)
followed by a normal ASCII-armored detached signature. gpg skips the header, so you can
check one signature by hand:

```sh
git cat-file commit <sha> | gpg --verify .sigs/commits/<sha>.asc -
```

A commit can't contain its own signature, so the commit that adds new signatures gets
signed on the next run.

Only trust a signature if its fingerprint matches one you got from somewhere other than
this repository. Anyone who can push here can also add a key to `keys/`.
