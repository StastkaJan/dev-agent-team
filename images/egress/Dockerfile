# dat box egress (stack.rs `egress_run_args`): routes one box's traffic to the public internet.
# dat passes the iptables rules as the command; the image only carries the tools.
FROM alpine:3.20
RUN apk add --no-cache iptables iproute2
