# 仅用于隔离的协议与内核测试，不随产品分发。
FROM alpine:3.25
RUN --mount=type=secret,id=ca_bundle,target=/etc/ssl/certs/ca-certificates.crt \
    apk add --no-cache aria2 ipset iptables iptables-legacy python3
