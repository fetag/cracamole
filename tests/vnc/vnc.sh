#!/bin/sh
# :1 -> 5901, 800x600, VNC password authentication
# :2 -> 5902, 640x480, no authentication
# :3 -> 5903, 1920x1080, VNC password authentication (1080p acceptance fixture)
set -eu
printf '%s\n' "$VNC_PASSWORD" | vncpasswd -f > /tmp/passwd
chmod 600 /tmp/passwd
Xvnc :1 -geometry 800x600 -depth 24 -rfbport 5901 -rfbauth /tmp/passwd -SecurityTypes VncAuth -AlwaysShared &
Xvnc :2 -geometry 640x480 -depth 24 -rfbport 5902 -SecurityTypes None -AlwaysShared &
Xvnc :3 -geometry 1920x1080 -depth 24 -rfbport 5903 -rfbauth /tmp/passwd -SecurityTypes VncAuth -AlwaysShared &
sleep 2
for d in 1 2 3; do
  DISPLAY=:$d xsetroot -solid '#336699'
  DISPLAY=:$d xterm -geometry 40x10+20+20 -bg black -fg white -fa DejaVuSansMono -fs 14 &
done
wait
