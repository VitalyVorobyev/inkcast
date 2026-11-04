#!/bin/sh
# usbnet-probe.app: collects what we need to decide whether USB networking
# (CDC-ECM gadget) can be enabled on this PocketBook. Read-only: it changes nothing.
# Install with `cargo xtask probe`, run from Applications, then `cargo xtask log`.

# Write next to the app on user storage (fixed path: $0 may be relative or a symlink).
OUT=/mnt/ext1/applications/usbnet-probe.log
[ -d /mnt/ext1/applications ] || OUT="$(dirname "$0")/usbnet-probe.log"
dialog 1 "" "USB probe running, please wait…" "" & DPID=$!
exec >"$OUT" 2>&1
echo "script: $0"

section() { echo; echo "=== $1 ==="; }

section "identity"
date
id
uname -a
cat /proc/version 2>/dev/null
cat /proc/cpuinfo 2>/dev/null | grep -iE 'hardware|model name|revision' | head -5
[ -f /mnt/secure/su ] && echo "root helper: /mnt/secure/su present" || echo "root helper: none"
ls -la /ebrmain/config 2>/dev/null | head -20

section "firmware"
cat /ebrmain/config/firmware 2>/dev/null
ls /ebrmain/bin 2>/dev/null | head -50

section "network interfaces"
ip addr 2>/dev/null || ifconfig -a 2>/dev/null
ls /sys/class/net 2>/dev/null

section "usb gadget support"
lsmod 2>/dev/null || cat /proc/modules
echo "-- modules on disk:"
find / -xdev \( -name 'g_ether*.ko' -o -name 'g_cdc*.ko' -o -name 'usb_f_ecm*.ko' -o -name 'usb_f_rndis*.ko' \
  -o -name 'u_ether*.ko' -o -name 'libcomposite*.ko' -o -name 'g_file_storage*.ko' -o -name 'g_mass_storage*.ko' \) 2>/dev/null
echo "-- configfs:"
grep configfs /proc/filesystems 2>/dev/null
mount | grep -E 'configfs|usb' 2>/dev/null
ls -la /sys/kernel/config/usb_gadget 2>/dev/null
echo "-- UDC controllers:"
ls -la /sys/class/udc 2>/dev/null
for f in /sys/class/udc/*/state /sys/class/udc/*/function; do [ -f "$f" ] && echo "$f: $(cat "$f")"; done
echo "-- kernel config (if exposed):"
(zcat /proc/config.gz 2>/dev/null || true) | grep -E 'USB_GADGET|USB_ETH|USB_F_ECM|USB_F_RNDIS|USB_CONFIGFS|USB_LIBCOMPOSITE|USB_G_'
echo "-- usb-related sysfs:"
ls /sys/bus/platform/drivers 2>/dev/null | grep -iE 'usb|otg|udc|musb|sunxi'
ls /sys/module 2>/dev/null | grep -iE 'usb|gadget|ether|ecm|rndis|mass|storage|otg'

section "usb scripts in firmware"
grep -rlE 'g_file_storage|g_mass_storage|mass_storage|g_ether|usb_gadget' /ebrmain /etc 2>/dev/null | head -20

section "done"
echo "ok"
sync
kill $DPID 2>/dev/null
dialog 1 "" "USB probe finished. Connect USB (PC link) and run: cargo xtask log" "OK" &
sleep 4
kill $! 2>/dev/null
