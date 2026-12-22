# Hamster Wheel container image, built from source.
#
#   docker build -f packaging/docker/Dockerfile -t hamster-wheel \
#       --build-arg HAMSTER_BUILD_STAMP="$(git describe --tags --always --dirty --abbrev=12)" .
#   docker run --init -p 8080:8080 hamster-wheel
#
# The binary is built on Debian bookworm and runs on bookworm-slim, so the
# glibc it links against is the one it runs with. doc/LINUX_PACKAGING.md
# covers adding PHP and what was verified.

FROM rust:1-slim-bookworm AS build
WORKDIR /src
# .dockerignore leaves .git out of the context, so the build stamp the binary
# reports comes from this argument; without it the binary says "unknown".
ARG HAMSTER_BUILD_STAMP=
ENV HAMSTER_BUILD_STAMP=$HAMSTER_BUILD_STAMP
COPY . .
# THIRD_PARTY_LICENSES.md must describe this Cargo.lock (see
# packaging/third-party-licenses.py).
RUN test "$(tr -d '\r' <Cargo.lock | sha256sum | cut -d' ' -f1)" = \
         "$(tr -d '\r' <THIRD_PARTY_LICENSES.md | sed -n 's/^Cargo.lock sha256 (line endings normalised): //p')" \
    || { echo "THIRD_PARTY_LICENSES.md is out of date with Cargo.lock" >&2; exit 1; }
RUN cargo build --release --locked \
    && install -D -m 0755 target/release/hamster-wheel /out/usr/bin/hamster-wheel \
    && mkdir -p /out/usr/share/hamster-wheel/php-worker \
    && for file in $(tr -d '\r' <packaging/php-worker-files.txt | grep -v '^#' | grep -v '^$'); do \
           install -m 0644 "fixtures/php-worker/$file" /out/usr/share/hamster-wheel/php-worker/; \
       done \
    && install -D -m 0644 packaging/linux/public/index.html /out/usr/share/hamster-wheel/public/index.html \
    && install -D -m 0644 packaging/docker/hamster.toml /out/etc/hamster-wheel/hamster.toml \
    && install -D -m 0644 LICENSE /out/usr/share/doc/hamster-wheel/LICENSE \
    && install -D -m 0644 THIRD_PARTY_LICENSES.md /out/usr/share/doc/hamster-wheel/THIRD_PARTY_LICENSES.md

FROM debian:bookworm-slim
LABEL org.opencontainers.image.vendor="KonexForge" \
      org.opencontainers.image.authors="KonexForge <contact@konexforge.com>" \
      org.opencontainers.image.url="https://konexforge.com" \
      org.opencontainers.image.source="https://github.com/cmm-cmm/Hamster-Wheel" \
      org.opencontainers.image.licenses="MIT"
RUN groupadd --system --gid 10001 hamster-wheel \
    && useradd --system --uid 10001 --gid hamster-wheel --home-dir /nonexistent \
       --no-create-home --shell /usr/sbin/nologin hamster-wheel
COPY --from=build /out/ /
USER hamster-wheel
EXPOSE 8080
# SIGTERM (docker stop) drains connections and stops PHP workers; give it
# longer than Docker's default 10 s with `docker stop -t` if requests can.
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/hamster-wheel"]
CMD ["--config", "/etc/hamster-wheel/hamster.toml"]
