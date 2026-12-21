# Runtime-only image around a binary already built by .github/workflows/release.yml.
# The build context is the unpacked release archive, not the source tree.
# Keep the runtime settings in step with the final stage of cracamole-web.Dockerfile.
FROM alpine:3
RUN apk add --no-cache font-noto-cjk \
 && adduser -D -u 1000 cracamole \
 && mkdir -p /data && chown cracamole:cracamole /data && chmod 700 /data
COPY --chmod=755 cracamole-web /usr/local/bin/cracamole-web
COPY licenses /usr/share/licenses
ENV CRACAMOLE_HTTP_BIND=0.0.0.0:8080 CRACAMOLE_DATA_DIR=/data CRACAMOLE_FONT_DIRS=/usr/share/fonts
USER cracamole
VOLUME ["/data"]
EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=3s CMD wget -q -O /dev/null http://127.0.0.1:8080/health || exit 1
ENTRYPOINT ["/usr/local/bin/cracamole-web"]
