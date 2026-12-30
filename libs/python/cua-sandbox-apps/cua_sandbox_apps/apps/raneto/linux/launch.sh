#!/bin/bash

# Launch Raneto with required configuration
INSTALL_DIR="$HOME/raneto"
cd "$INSTALL_DIR"

# Set required environment variables
# Whoever knows it can forge a login session.
SESSION_SECRET="$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')"
export SESSION_SECRET
export PORT="${PORT:-8080}"

# Start the server
echo "Starting Raneto server on port $PORT..."
npm start