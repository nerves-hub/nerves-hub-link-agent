#!/bin/bash
# Make the rig's device CA, once: the CA NervesHub is told to trust, and the
# one the guest signs its own certificate with.
#
#   ./test/mtls/make-ca.sh
#
# Written to tmp/mtls/seed/, which is not committed. The private key is there
# too. It signs test devices for a NervesHub on a workstation and nothing else.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
seed="$root/tmp/mtls/seed"
mkdir -p "$seed"

if [ -f "$seed/device-ca.pem" ]; then
    echo "device CA already exists: $seed/device-ca.pem"
    exit 0
fi

openssl ecparam -name prime256v1 -genkey -noout -out "$seed/device-ca-key.pem"

# NervesHub looks a CA up by its subject key identifier, and matches a device
# to it by the device certificate's authority key identifier. A CA without
# the first is one it cannot find.
openssl req -x509 -new -key "$seed/device-ca-key.pem" \
    -subj "/O=nhla-mtls-rig/CN=nhla mtls rig device CA" \
    -days 365 \
    -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -addext "subjectKeyIdentifier=hash" \
    -out "$seed/device-ca.pem"

chmod 0600 "$seed/device-ca-key.pem"
openssl x509 -in "$seed/device-ca.pem" -noout -subject -enddate
