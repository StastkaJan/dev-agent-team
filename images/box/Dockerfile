# dat stack box (stack.rs): runs under --runtime=sysbox-runc with its own dockerd.
# dat starts it with `--entrypoint dockerd … --host=unix:///var/run/docker.sock`; never use the
# stock dind entrypoint, which also opens an unauthenticated API on :2375.
FROM docker:29-dind
RUN apk add --no-cache findutils coreutils
