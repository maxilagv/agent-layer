FROM mcr.microsoft.com/playwright:v1.64.1-noble AS runtime
USER root
RUN apt-get update && apt-get install -y --no-install-recommends python3-venv && rm -rf /var/lib/apt/lists/*
RUN python3 -m venv /opt/acceptance && /opt/acceptance/bin/pip install --no-cache-dir fastapi==0.121.1 uvicorn==0.38.0
ENV PATH="/opt/acceptance/bin:${PATH}" PYTHONDONTWRITEBYTECODE=1
COPY tests/fixtures/inventory/frontend/package*.json /frontend-build/
RUN cd /frontend-build && npm ci --ignore-scripts --no-audit
USER pwuser
WORKDIR /tmp
CMD ["python3","-m","uvicorn","app:app","--app-dir","/candidate/backend","--host","0.0.0.0","--port","8871"]

FROM runtime AS oracle
USER root
COPY tests/acceptance/package*.json /driver/
RUN cd /driver && npm ci --ignore-scripts --no-audit
COPY tests/acceptance/inventory.mjs /driver/inventory.mjs
USER pwuser
CMD ["node","/driver/inventory.mjs"]
