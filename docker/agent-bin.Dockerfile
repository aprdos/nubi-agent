# The prebuilt nubi-agent the managed sandbox copies instead of compiling:
# a scratch image holding only /nubi-agent, pushed to
# <registry>/nubi-agent-bin:<commit> by .github/workflows/agent-bin.yml.
#
# Built on bookworm so the binary needs no glibc newer than the sandbox's
# debian:bookworm-slim. reqwest uses rustls: no OpenSSL at runtime.
#
#   docker build -f docker/agent-bin.Dockerfile -t nubi-agent-bin .
FROM rust:1.100.1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --locked --release --bin nubi-agent \
 && cp target/release/nubi-agent /nubi-agent

FROM scratch
COPY --from=build /nubi-agent /nubi-agent
