#!/bin/busybox sh
# PID 1 of a FRACT job VM. Runs one command as an unprivileged user with no
# network, writes its exit status and /job/out to the output disk, and halts.
/bin/busybox --install -s /bin
export PATH=/bin
mount -t devtmpfs dev /dev
mount -t proc proc /proc
mount -t sysfs sys /sys
for m in virtio_mmio virtio_pci virtio_blk crc32c_generic squashfs ext4 overlay; do modprobe "$m" >/dev/null 2>&1; done
fail() { echo "fract-vm: $*"; reboot -f; }

# Disks are found by their serial: the order they appear in differs between
# machine types.
disk() {
    for d in /sys/block/vd*; do
        [ "$(cat "$d/serial" 2>/dev/null)" = "$1" ] && echo "/dev/${d##*/}" && return 0
    done
    return 1
}
i=0
until root_disk=$(disk root) && job_disk=$(disk job) && out_disk=$(disk out); do
    [ $i -lt 100 ] || fail "a virtual disk is missing"
    sleep 0.05
    i=$((i + 1))
done

mount -t squashfs -o ro "$root_disk" /lower || fail "cannot mount the root image"
mount -t tmpfs -o size=64m tmpfs /over && mkdir /over/u /over/w || fail "cannot make a scratch layer"
mount -t overlay -o nosuid,nodev,lowerdir=/lower,upperdir=/over/u,workdir=/over/w overlay /root || fail "cannot mount the root"
mkdir -p /root/job /root/fract /root/proc /root/dev /root/tmp
mount -t ext4 -o nosuid,nodev "$job_disk" /root/job || fail "cannot mount the job disk"
mount -t tmpfs -o nosuid,nodev,mode=1777 tmpfs /root/tmp
mount -t proc -o nosuid,nodev,noexec proc /root/proc
# Only the character devices a program expects; the disks stay out of reach.
mount -t tmpfs -o nosuid,mode=755 tmpfs /root/dev
for d in null:1:3 zero:1:5 full:1:7 random:1:8 urandom:1:9; do
    IFS=: read -r name major minor <<EOD
$d
EOD
    mknod -m 666 "/root/dev/$name" c "$major" "$minor"
done
mkdir /root/dev/shm && mount -t tmpfs -o nosuid,nodev,mode=1777 tmpfs /root/dev/shm
ln -s /proc/self/fd /root/dev/fd
cp /bin/busybox /root/fract/busybox
cp /run.sh /root/fract/run.sh
chmod 755 /root/fract /root/fract/busybox
mkdir -p /root/job/home /root/job/out
chown -R 65534:65534 /root/job
mkdir -p /root/etc
echo 'fractjob:x:65534:65534::/job/home:/bin/sh' >>/root/etc/passwd
echo 'fractjob:x:65534:' >>/root/etc/group
chmod 755 /root/fract/run.sh
echo 4096 >/proc/sys/kernel/pid_max
stty -F /dev/console -onlcr 2>/dev/null
# Everything before this line is boot noise; the host discards it.
echo "@@fract-job-output@@"

chroot /root /fract/busybox setpriv --nnp /fract/busybox su -s /fract/run.sh fractjob </dev/null 2>&1
status=$?

# Nothing of the job may still be writing while its results are read.
kill -9 -1 2>/dev/null
sleep 0.1
packed=1
if [ -d /root/job/out ] && [ ! -L /root/job/out ]; then
    if (cd /root/job && tar -cf - out; echo $? >/tar-status) | dd of="$out_disk" bs=4096 seek=1 conv=notrunc 2>/dev/null; then
        packed=$(cat /tar-status)
    fi
fi
printf 'FRACT1 %d %d\n' "$status" "$packed" | dd of="$out_disk" bs=4096 conv=notrunc 2>/dev/null
sync
reboot -f
