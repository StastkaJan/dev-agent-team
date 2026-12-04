# dat stack box (stack.rs): runs under --runtime=sysbox-runc with its own dockerd.
# dat starts it with `--entrypoint dockerd … --host=unix:///var/run/docker.sock`; never use the
# stock dind entrypoint, which also opens an unauthenticated API on :2375.
# Pinned to a minor and a digest so a rebuild can't change the inner dockerd under a box.
# To bump: `docker pull docker:<new>-dind`, read the digest with
# `docker image inspect --format '{{index .RepoDigests 0}}' docker:<new>-dind`, edit both here.
FROM docker:29.9.2-dind@sha256:9e79b879b177fbd72c34376a3dd3d91747da5db49e1f560f76aea59561471977
RUN apk add --no-cache findutils coreutils
