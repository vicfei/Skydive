#!/bin/sh
# The Skydive dev desktop: a TigerVNC session on :1, bound to localhost only.
#
#   scripts/desktop-session.sh start    # one command to bring it up
#   scripts/desktop-session.sh stop     # a separate command to take it down
#
# Access is by SSH tunnel only (ssh -L 5901:127.0.0.1:5901 ...), never by
# opening the port. The VNC password lives outside any repository; five failed
# attempts make the server blacklist the address for ten minutes, so paste it,
# do not type it.
set -eu

DISPLAY_NUMBER=1
GEOMETRY=1280x800
DEPTH=24
PIDFILE="$HOME/.vnc/skydive-session.pid"

start() {
    if [ -S "/tmp/.X11-unix/X${DISPLAY_NUMBER}" ]; then
        echo "session :${DISPLAY_NUMBER} is already up"
        exit 0
    fi
    mkdir -p "$HOME/.vnc"
    if [ ! -f "$HOME/.vnc/xstartup" ]; then
        cat > "$HOME/.vnc/xstartup" << 'EOF'
#!/bin/sh
xterm -geometry 100x30+40+40 -title "Skydive dev shell" &
exec dbus-launch --exit-with-session openbox-session
EOF
        chmod +x "$HOME/.vnc/xstartup"
    fi
    tigervncserver ":${DISPLAY_NUMBER}" \
        -localhost yes \
        -geometry "${GEOMETRY}" \
        -depth "${DEPTH}"
    echo "session :${DISPLAY_NUMBER} is up on 127.0.0.1:590${DISPLAY_NUMBER} (localhost only)"
}

stop() {
    tigervncserver -kill ":${DISPLAY_NUMBER}" || true
    rm -f "$PIDFILE"
    echo "session :${DISPLAY_NUMBER} is down"
}

status() {
    if [ -S "/tmp/.X11-unix/X${DISPLAY_NUMBER}" ]; then
        echo "session :${DISPLAY_NUMBER} is up"
    else
        echo "session :${DISPLAY_NUMBER} is down"
    fi
}

case "${1:-status}" in
    start) start ;;
    stop) stop ;;
    status) status ;;
    *) echo "usage: $0 start|stop|status" >&2; exit 2 ;;
esac
