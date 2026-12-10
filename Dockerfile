# KuraSQL のサーバー（MySQL と同じ通信方式。ポート 3306）
#   docker run -d -p 3306:3306 -e KURASQL_PASSWORD=秘密 -v kurasql-data:/data ghcr.io/lets2009/kurasql
FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked --bin kurasql

FROM debian:trixie-slim
COPY --from=build /src/target/release/kurasql /usr/local/bin/kurasql
VOLUME /data
EXPOSE 3306
# データベース名はファイル名（app.hdb → app）。--database で変えられる
ENV KURASQL_DATABASE=app
CMD ["sh", "-c", "exec kurasql serve /data/${KURASQL_DATABASE}.hdb --bind 0.0.0.0 --port 3306"]
