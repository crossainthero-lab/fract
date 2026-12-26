# Runs as root inside a throwaway Alpine container. Writes the guest kernel and
# a minimal initramfs to /out. Nothing here runs on the host.
set -eu
apk add --no-cache linux-virt busybox-static kmod cpio >/dev/null 2>&1 || apk add --no-cache linux-virt busybox-static kmod cpio
kver=$(ls /lib/modules | head -n1)
r=$(mktemp -d)
mkdir -p "$r/bin" "$r/dev" "$r/proc" "$r/sys" "$r/lower" "$r/over" "$r/root" "$r/lib/modules/$kver"
cp /bin/busybox.static "$r/bin/busybox"
for m in virtio_mmio virtio_pci virtio_blk squashfs ext4 overlay crc32c_generic; do
    modprobe -S "$kver" --show-depends "$m" 2>/dev/null | while read -r how path _; do
        [ "$how" = insmod ] || continue
        mkdir -p "$r$(dirname "$path")"
        cp "$path" "$r$path"
    done || true
done
cp /lib/modules/"$kver"/modules.* "$r/lib/modules/$kver/"
cp /guest-init.sh "$r/init"
chmod 755 "$r/init"
(cd "$r" && find . | cpio -o -H newc --quiet | gzip -9) > /out/initrd
cp /boot/vmlinuz-virt /out/vmlinuz
echo "$kver" > /out/kernel-version
chmod 644 /out/vmlinuz /out/initrd /out/kernel-version
