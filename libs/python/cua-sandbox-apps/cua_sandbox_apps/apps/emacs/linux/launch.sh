#!/bin/bash
export DISPLAY=:1

# Launch Emacs in background
emacs > /dev/null 2>&1 &
echo "Emacs started with PID: $!"

# Wait a moment for it to render
sleep 3
