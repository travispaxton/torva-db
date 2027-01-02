FROM eclipse-temurin:21-jre
ADD --checksum=sha256:660e7b331afbf57249801377f8352d12d953c838bf94e1dedd6b4c42bc6766c8 --chmod=644 https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar /opt/tla2tools.jar
WORKDIR /spec
COPY *.tla *.cfg ./
ENTRYPOINT ["java", "-XX:+UseParallelGC", "-XX:MaxRAMPercentage=70", "-cp", "/opt/tla2tools.jar", "tlc2.TLC", "-workers", "auto", "-metadir", "/tmp/tlc", "Storage.tla", "-config"]
CMD ["Sync.cfg"]
