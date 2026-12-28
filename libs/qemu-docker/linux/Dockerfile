FROM trycua/qemu-local:latest

COPY src/vm/setup/. /oem/

COPY --chmod=755 src/entry.sh /entry.sh

ENV RAM_SIZE="8G"
ENV CPU_CORES="8"
ENV DISK_SIZE="64G"
# QEMU Machine Protocol for VM control. It has no authentication, so it listens
# on a UNIX socket in a directory that entry.sh makes private, never on TCP.
ENV ARGUMENTS="-qmp unix:/run/cua-qmp/qmp.sock,server=on,wait=off"

EXPOSE 3211 8006

ENTRYPOINT ["/entry.sh"]