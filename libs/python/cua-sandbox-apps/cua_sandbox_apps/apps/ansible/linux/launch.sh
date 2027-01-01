#!/bin/bash

# Launch Ansible with version and help information
# This script runs ansible commands in a terminal for visibility

xfce4-terminal --title="Ansible" --geometry=120x40 -x bash -c 'ansible --version; ansible --help; exec bash' &

sleep 2