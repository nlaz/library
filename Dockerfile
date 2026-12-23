# What `flop bog deploy --package library-bog` builds and runs on Flower
# Computer: the shared-shelf bog in apps/library-bog. Nothing else of the
# workspace is compiled, but cargo loads every member's manifest, so the
# sources come along (see .dockerignore for what never does).
#   bog-build  Rust, a C and C++ compiler, make, pkg-config, OpenSSL's headers
#   bog-run    Debian 13 with certificates, time zones and OpenSSL's libraries
# The encoders build script fetches the text model from HuggingFace during
# the build, once per build: the builder needs network access to it.
FROM public.ecr.aws/flowercomputer/bog-build:1 AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p library-bog --bin library-bog --no-default-features

FROM public.ecr.aws/flowercomputer/bog-run:1
COPY --from=build /src/target/release/library-bog /app/server
CMD ["/app/server"]
