# The mTLS rig

Boots a small Linux guest under QEMU, gives it a device identity, and waits for
the agent in it to join a NervesHub over mutual TLS. Three ways of holding the
key:

| | |
| --- | --- |
| `file` | The key and certificate are PEM files. |
| `softhsm` | The key is generated inside a SoftHSM token and never exists outside it. The certificate is on the token too. |
| `tpm` | The key is generated inside a TPM, through `tpm2-pkcs11`. The certificate is a file. The TPM is `swtpm`, run in a container. |

In the two HSM modes the guest generates the key in the token, reads out the
public half, and has the rig's CA issue a certificate for it. That is how a
device with a secure element is provisioned on a factory line, except that here
the guest is its own factory and holds the CA key.

## What it needs

- docker, `qemu-system-x86_64` or `qemu-system-aarch64`, and KVM (or patience)
- a `nerves_hub_web` checkout running in development mode

The guest is built for whatever the host is, so QEMU can use KVM. It is not
the A/B device image in the top-level Dockerfile: that one exists to exercise
a bootloader, this one to exercise an HSM, and the agent in it runs the
sandbox tool.

## Running it

Once:

```bash
# The CA the rig's devices are signed by.
./test/mtls/make-ca.sh

# The root that signs NervesHub's development device endpoint, so the guest
# can verify the server. Verification stays on.
cp /path/to/nerves_hub_web/test/fixtures/ssl/ca.pem tmp/mtls/seed/server-ca.pem

# Tell NervesHub to trust the rig's CA and to create a device the first time
# one of its certificates connects.
(cd /path/to/nerves_hub_web && \
    mix run "$OLDPWD/test/mtls/register-ca.exs" "$OLDPWD/tmp/mtls/seed/device-ca.pem")
```

Then, with NervesHub running (`mix phx.server`):

```bash
./test/mtls/run.sh file
./test/mtls/run.sh softhsm
./test/mtls/run.sh tpm
```

Each exits 0 once the agent logs `joined as <serial>`, and leaves the guest's
console in `tmp/mtls/<mode>/console.log`. A new serial is used every run, so
each one is a new device in NervesHub, tagged `mtls-rig`.

NervesHub's development config puts the device endpoint on `WEB_PORT + 1`,
4001 unless you moved it. To point the rig somewhere else:

```bash
NHLA_PORT=4101 ./test/mtls/run.sh tpm
```

The guest reaches the host at `10.0.2.2`, QEMU's user-mode network, and calls
it `device.nerves-hub.org`, the name on NervesHub's development certificate.

## What is not here

The token tests that need no NervesHub and no QEMU are in
`tests/mtls_pkcs11.rs`: every key type against a TLS server in both protocol
versions, and the errors for a wrong PIN, a missing key and an ambiguous URI.
They need SoftHSM installed and are ignored without it.
