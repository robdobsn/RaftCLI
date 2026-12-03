# check=skip=InvalidDefaultArgInFrom
# The ESP-IDF version is set only by ESP_IDF_VERSION in systypes/Common/features.cmake (or for one SysType in
# systypes/<SysType>/features.cmake). "raft build" supplies it as a build-arg, so there is deliberately no default
# here (hence the check skipped above): a plain "docker build" needs --build-arg ESP_IDF_VERSION=v<version>.
ARG ESP_IDF_VERSION
FROM espressif/idf:${ESP_IDF_VERSION}
WORKDIR /project
# Install dependencies required for Node.js install
RUN apt-get update && apt-get install -y curl software-properties-common && \
    curl -fsSL https://deb.nodesource.com/setup_20.x | bash - && \
    apt-get update && apt-get install -y nodejs g++
# Verify the installation of the specific Node.js version
RUN node -v && npm -v
# Configure Git to treat all repos (the project and ESP-IDF with its submodules) as safe - system-wide so it
# applies whichever user the container runs as ("raft build" also sets this via environment variables)
RUN git config --system --add safe.directory '*'
