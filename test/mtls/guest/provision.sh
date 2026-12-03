#!/bin/bash
# Give the guest a device identity, the way the kernel command line says to:
#
#   nhla.mode=file      key and certificate in files
#   nhla.mode=softhsm   key generated in a SoftHSM token, certificate beside it
#   nhla.mode=tpm       key generated in the TPM, certificate in a file
#
# In the two HSM modes the private key is generated *inside* the token and is
# never anywhere else. The certificate is then issued for its public half,
# which is how a device with a secure element is provisioned at a factory.
#
# The CA that signs it is in /seed, private key and all, because this is a test
# rig and the guest is its own factory. On a real line the CA key stays with
# whoever runs the line.
set -euo pipefail

word() { tr ' ' '\n' < /proc/cmdline | sed -n "s/^$1=//p" | head -1; }

mode="$(word nhla.mode)"
serial="$(word nhla.serial)"
host="$(word nhla.host)"
port="$(word nhla.port)"

mode="${mode:-file}"
serial="${serial:-mtls-$mode-0001}"
host="${host:-device.nerves-hub.org}"
port="${port:-4101}"

pin=1234
id=01
label=nerves-hub

echo "nhla-provision: mode=$mode serial=$serial server=$host:$port"

# QEMU's user-mode network puts the host at 10.0.2.2, and NervesHub's
# development certificate is for a name, not for that address.
grep -q " $host\$" /etc/hosts || echo "10.0.2.2 $host" >> /etc/hosts

install -d -o agent -g agent -m 0700 /data/nerves-hub
cd /data/nerves-hub

# NervesHub finds the device's CA by the certificate's authority key
# identifier, so the certificate has to carry one.
cat > /tmp/device.ext <<'EXT'
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = clientAuth
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid:always
EXT

# Issue a certificate for the public key in $1.
issue() {
    openssl x509 -new -subj "/O=nhla-mtls-rig/CN=$serial" \
        -force_pubkey "$1" \
        -CA /seed/device-ca.pem -CAkey /seed/device-ca-key.pem \
        -days 30 -extfile /tmp/device.ext \
        -out device-cert.pem
}

case "$mode" in
file)
    openssl ecparam -name prime256v1 -genkey -noout -out device-key.pem
    openssl pkey -in device-key.pem -pubout -out device-pub.pem
    issue device-pub.pem
    chmod 0600 device-key.pem

    identity="certificate = \"/data/nerves-hub/device-cert.pem\"
private_key = \"/data/nerves-hub/device-key.pem\""
    ;;

softhsm)
    module="$(find /usr/lib -name libsofthsm2.so | head -1)"

    install -d -o agent -g agent -m 0700 /data/softhsm
    printf 'directories.tokendir = /data/softhsm\nobjectstore.backend = file\nlog.level = ERROR\n' \
        > /data/softhsm2.conf
    export SOFTHSM2_CONF=/data/softhsm2.conf

    softhsm2-util --init-token --free --label device --pin "$pin" --so-pin 5678

    # Generated in the token. There is no key file to remove afterwards,
    # because there never was one.
    pkcs11-tool --module "$module" --token-label device --login --pin "$pin" \
        --keypairgen --key-type EC:prime256v1 --label "$label" --id "$id"

    pkcs11-tool --module "$module" --token-label device \
        --read-object --type pubkey --id "$id" -o /tmp/device-pub.der
    openssl pkey -pubin -inform DER -in /tmp/device-pub.der -out device-pub.pem
    issue device-pub.pem

    # The certificate goes on the token too, so both halves are found there.
    openssl x509 -in device-cert.pem -outform DER -out /tmp/device-cert.der
    pkcs11-tool --module "$module" --token-label device --login --pin "$pin" \
        --write-object /tmp/device-cert.der --type cert --label "$label" --id "$id"

    chown -R agent:agent /data/softhsm
    printf '%s\n' "$pin" > pin

    identity="certificate = \"pkcs11:token=device;object=$label;type=cert\"
private_key = \"pkcs11:token=device;object=$label;type=private\"

[identity.pkcs11]
module = \"$module\"
pin_file = \"/data/nerves-hub/pin\""
    ;;

tpm)
    module="$(find /usr/lib -name 'libtpm2_pkcs11.so*' | head -1)"

    [ -c /dev/tpmrm0 ] || { echo "nhla-provision: no TPM at /dev/tpmrm0" >&2; exit 1; }

    install -d -o agent -g agent -m 0700 /data/tpm2_pkcs11
    export TPM2_PKCS11_STORE=/data/tpm2_pkcs11
    export TPM2_PKCS11_TCTI=device:/dev/tpmrm0
    export TPM2TOOLS_TCTI=device:/dev/tpmrm0

    # A primary key in the TPM, a token under it, and a P-256 key under that.
    # The store on disk holds the key wrapped by the TPM: without this TPM it
    # is noise.
    tpm2_ptool init --path "$TPM2_PKCS11_STORE"
    tpm2_ptool addtoken --path "$TPM2_PKCS11_STORE" --pid 1 \
        --label device --sopin 5678 --userpin "$pin"
    tpm2_ptool addkey --path "$TPM2_PKCS11_STORE" --label device --userpin "$pin" \
        --algorithm ecc256 --key-label "$label" --id "$id"

    pkcs11-tool --module "$module" --token-label device \
        --read-object --type pubkey --label "$label" -o /tmp/device-pub.der
    openssl pkey -pubin -inform DER -in /tmp/device-pub.der -out device-pub.pem
    issue device-pub.pem

    chown -R agent:agent /data/tpm2_pkcs11
    printf '%s\n' "$pin" > pin

    # The certificate from a file and the key from the TPM, with everything
    # about the token in the URI: the other arrangement the agent accepts.
    identity="certificate = \"/data/nerves-hub/device-cert.pem\"
private_key = \"pkcs11:token=device;object=$label;type=private?module-path=$module&pin-source=/data/nerves-hub/pin\""
    ;;

*)
    echo "nhla-provision: unknown nhla.mode=$mode" >&2
    exit 1
    ;;
esac

chown -R agent:agent /data/nerves-hub
chmod 0600 /data/nerves-hub/pin 2>/dev/null || true

cat > /etc/nerves-hub-link-agent.toml <<TOML
[server]
host = "$host"
port = $port
# The root NervesHub's device endpoint is signed by. Verified, as on a device.
ca_certificate = "/seed/server-ca.pem"
reconnect_backoff_secs = [2]

[identity]
$identity

[update_tool]
name = "sandbox"
work_dir = "/var/lib/nerves-hub-link-agent/sandbox"
initial_firmware = { uuid = "00000000-0000-4000-8000-00000000a001", version = "1.0.0", product = "mtls-rig", platform = "qemu", architecture = "$(uname -m)" }

[ipc]
socket = "/run/nerves-hub-link-agent/agent.sock"
TOML

chown root:agent /etc/nerves-hub-link-agent.toml
chmod 0640 /etc/nerves-hub-link-agent.toml

echo "nhla-provision: done, device certificate:"
openssl x509 -in device-cert.pem -noout -subject -issuer -fingerprint -sha256
