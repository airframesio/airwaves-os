FROM headscale/headscale:0.29.5@sha256:780ed2f9e85719a2211277433f2c8afb45105d0d25031949a6848a485f9e216d AS hs
FROM python:3.13-slim
COPY --from=hs /ko-app/headscale /usr/local/bin/headscale
COPY broker.py /broker.py
ENTRYPOINT ["python","-B","/broker.py"]
