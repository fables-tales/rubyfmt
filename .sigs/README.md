# Signatures

Detached OpenPGP signatures for this repository's history. They are stored as ordinary files,
so no commit or tag has been rewritten to add them. `script/sign_history` creates them and
`script/sign_history --verify` checks them. To set up a key and start signing, see
[docs/sigs.md](../docs/sigs.md).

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

## File format

A file can carry signatures from several keys. The early history was signed with an Ed25519
key through gpg; newer signatures are post-quantum (ML-DSA-65+Ed25519, OpenPGP v6) and made
with [Sequoia](https://sequoia-pgp.org/) (`sq`). Signing adds a signature next to the ones
already there and never removes one, except for a tag that has moved: its old signatures
cover a statement that's no longer true, so they're replaced.

Each file starts with a short header: a `Signer` and `Key` (fingerprint) pair per signature,
then `Object` and `Payload`. After a blank line comes one ASCII-armored signature block per
signature, in the same order as the pairs. A post-quantum block, which gpg can't read, has
an anchor line right before it that names its key:

```
Signer: Fable Tales <fable@talenet.org>
Key: 00E718F17C1543911A469681BAE0CEACA7D17E64
Signer: Fable Tales <fable@talenet.org>
Key: 9CCD5A0F42A0A63209D356D80EE857A9252E79F1CD8812FFD65AA17726A13771
Object: <sha>
Payload: git cat-file commit <sha>

-----BEGIN PGP SIGNATURE-----
...gpg signature...
-----END PGP SIGNATURE-----

# post-quantum signature, gpg can't verify it: 9CCD5A0F42A0A63209D356D80EE857A9252E79F1CD8812FFD65AA17726A13771
-----BEGIN PGP SIGNATURE-----
...post-quantum signature...
-----END PGP SIGNATURE-----
```

To check the gpg signatures by hand, strip the post-quantum blocks and give gpg the rest:

```sh
strip_pq() { sed '/^# post-quantum signature/,/^-----END PGP SIGNATURE-----$/d' "$1"; }
git cat-file commit <sha> | gpg --verify <(strip_pq .sigs/commits/<sha>.asc) -
```

sq only reads the first block of a file, so to check any one block with sq (or gpg), cut it
out first. For block N:

```sh
block() { awk -v n="$1" '/^-----BEGIN PGP/ { i++ } i == n' "$2" | sed '/^-----END PGP/q'; }
git cat-file commit <sha> | gpg --verify <(block 1 .sigs/commits/<sha>.asc) -
git cat-file commit <sha> > /tmp/payload
sq verify --signature-file <(block 2 .sigs/commits/<sha>.asc) /tmp/payload
```

A commit can't contain its own signature, so the commit that adds new signatures gets
signed on the next run.

## Signing

`script/sign_history` signs with sq, using the key in `git config sigs.key` (or `-k
<fingerprint>`). A locked key's password is asked for once per run (sq doesn't keep keys
unlocked between commands); set `SQ_PASSWORD_FILE` to read it from a file instead.

## Verifying

`--verify` checks every signature block with sq, and with gpg when sq can't vouch for the
signer. A signer counts if sq authenticates it (your own sq keys, or ones you've linked) or
gpg does (your own gpg keys, or keys your keyring trusts fully or ultimately). A file fails if
any signature in it is bad, if the header doesn't match its signatures, or if none of its
signers counts. A good file that also carries a signature nobody vouches for is reported on
an `also:` line.

A key that's merely present in `keys/` or imported doesn't count: anyone who can push here
can add one. To accept another signer, check their fingerprint with them directly, then link
it with `sq cert import .sigs/keys/<fpr>.asc && sq pki link add --cert=<fpr> --all` (or, for
gpg, `gpg -u <your key> --quick-lsign-key <fpr>`). The output is a short summary that groups
failures by cause; `--verify -v` also lists every failing file.
