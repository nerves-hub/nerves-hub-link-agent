#!/bin/bash
# Boot the mTLS guest under QEMU and wait for it to join NervesHub.
#
#   ./test/mtls/run.sh file       # key and certificate in files
#   ./test/mtls/run.sh softhsm    # key generated in a SoftHSM token
#   ./test/mtls/run.sh tpm        # key generated in a TPM (swtpm, in a container)
#
# Needs, on the host: docker, qemu-system-<arch>, mke2fs, and a NervesHub in
# development mode whose device endpoint is on NHLA_PORT (default 4001), with
# the rig's CA registered. See test/mtls/README.md for the three commands that
# set that up.
#
# Exits 0 when the agent logs that it joined, 1 if it has not within
# NHLA_TIMEOUT seconds (default 180). The guest's console is left in
# tmp/mtls/<mode>/console.log either way.
set -euo pipefail

mode="${1:-file}"
port="${NHLA_PORT:-4001}"
host="${NHLA_HOST:-device.nerves-hub.org}"
timeout="${NHLA_TIMEOUT:-180}"
image="${NHLA_GUEST_IMAGE:-nhla-mtls-guest}"

root="$(cd "$(dirname "$0")/../.." && pwd)"
seed="$root/tmp/mtls/seed"
out="$root/tmp/mtls/$mode"
serial="mtls-$mode-$(date +%s)"

[ -f "$seed/device-ca.pem" ] || { echo "no device CA: run test/mtls/make-ca.sh first" >&2; exit 1; }
[ -f "$seed/server-ca.pem" ] || { echo "no $seed/server-ca.pem: copy NervesHub's test/fixtures/ssl/ca.pem there" >&2; exit 1; }

case "$(uname -m)" in
x86_64)  qemu=qemu-system-x86_64;  machine=(-M q35);  console=ttyS0;   tpm_device=tpm-tis ;;
aarch64) qemu=qemu-system-aarch64; machine=(-M virt); console=ttyAMA0; tpm_device=tpm-tis-device ;;
*) echo "no QEMU machine chosen for $(uname -m)" >&2; exit 1 ;;
esac

if [ -w /dev/kvm ]; then
    machine+=(-accel kvm -cpu host)
elif [ "$(uname -s)" = Darwin ]; then
    machine+=(-accel hvf -cpu host)
else
    echo "no KVM: emulating, which is slow" >&2
    machine+=(-cpu max)
fi

rm -rf "$out"
mkdir -p "$out"

echo "==> building the guest image"
docker build -q -f "$root/test/mtls/Dockerfile" --target guest -t "$image" "$root" > /dev/null

echo "==> making a disk from it"
container=$(docker create "$image")
swtpm=""
cleanup() {
    docker rm -f "$container" > /dev/null 2>&1 || true
    [ -n "$swtpm" ] && docker rm -f "$swtpm" > /dev/null 2>&1 || true
    [ -n "${qemu_pid:-}" ] && kill "$qemu_pid" > /dev/null 2>&1 || true
}
trap cleanup EXIT

# In a container, so that the device nodes and ownership in the image survive
# without this script needing root, and with the image's own mke2fs.
docker export "$container" | docker run --rm -i \
    -v "$out:/out" -v "$seed:/seed-in:ro" \
    --entrypoint bash "$image" -c '
        set -e
        mkdir /rootfs && tar -x -C /rootfs
        cp /seed-in/device-ca.pem /seed-in/device-ca-key.pem /seed-in/server-ca.pem /rootfs/seed/
        chmod 0644 /rootfs/seed/*.pem && chmod 0600 /rootfs/seed/device-ca-key.pem
        cp -L /rootfs/boot/vmlinuz /out/vmlinuz
        cp -L /rootfs/boot/initrd.img /out/initrd.img
        mke2fs -q -t ext4 -d /rootfs /out/disk.img 3G
        chmod a+rw /out/disk.img /out/vmlinuz /out/initrd.img'

args=(
    "${machine[@]}"
    -smp 2 -m 1024
    -rtc base=utc,clock=host
    -kernel "$out/vmlinuz"
    -initrd "$out/initrd.img"
    -append "root=/dev/vda rw console=$console systemd.journald.forward_to_console=1 nhla.mode=$mode nhla.serial=$serial nhla.host=$host nhla.port=$port"
    -drive "file=$out/disk.img,format=raw,if=virtio"
    -netdev user,id=net0
    -device virtio-net-pci,netdev=net0
    -nographic
)

if [ "$mode" = tpm ]; then
    echo "==> starting a software TPM"
    mkdir -p "$out/tpm"
    chmod 0777 "$out/tpm"

    # swtpm in a container, so the host needs nothing installed. QEMU talks to
    # it over a socket in a directory both can see, exactly as it would to one
    # running on the host.
    swtpm=$(docker run -d --rm -v "$out/tpm:/tpm" --entrypoint bash debian:trixie-slim -c '
        apt-get update -qq > /dev/null 2>&1
        apt-get install -y -qq swtpm > /dev/null 2>&1
        exec swtpm socket --tpm2 --tpmstate dir=/tpm \
            --ctrl type=unixio,path=/tpm/swtpm.sock,mode=0666 --flags not-need-init')

    for _ in $(seq 120); do
        [ -S "$out/tpm/swtpm.sock" ] && break
        sleep 1
    done
    [ -S "$out/tpm/swtpm.sock" ] || { echo "swtpm did not start" >&2; docker logs "$swtpm" >&2 || true; exit 1; }

    args+=(
        -chardev "socket,id=chrtpm,path=$out/tpm/swtpm.sock"
        -tpmdev emulator,id=tpm0,chardev=chrtpm
        -device "$tpm_device,tpmdev=tpm0"
    )
fi

echo "==> booting as $serial ($mode), console in $out/console.log"
"$qemu" "${args[@]}" < /dev/null > "$out/console.log" 2>&1 &
qemu_pid=$!

deadline=$(( $(date +%s) + timeout ))

while [ "$(date +%s)" -lt "$deadline" ]; do
    if grep -q "joined as $serial" "$out/console.log" 2> /dev/null; then
        echo "==> joined NervesHub as $serial"
        grep -a -E "nhla-provision:|pkcs11:|authenticating|joined as" "$out/console.log" | sed 's/^/    /' | tail -12
        echo "$serial" > "$out/serial"
        exit 0
    fi

    if ! kill -0 "$qemu_pid" 2> /dev/null; then
        echo "QEMU exited" >&2
        break
    fi

    sleep 2
done

echo "==> did not join within ${timeout}s; the end of the console:" >&2
tail -40 "$out/console.log" >&2
exit 1
