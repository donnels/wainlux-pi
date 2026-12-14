FROM docker.io/library/python@sha256:612257d84643cd0004760235eac1b33ca0b4b7d45910a9644033020e9a316487 AS build

RUN apk add --no-cache ffmpeg=9.1-r0 \
    && pip uninstall -y pip \
    && rm -rf /usr/local/lib/python*/ensurepip

COPY docker/analyze_laser_audio.py /usr/local/bin/analyze_laser_audio.py
COPY docker/timeline.js /usr/local/bin/timeline.js
COPY docker/audio_api.py /usr/local/bin/audio_api.py
COPY docker/test_analyze_laser_audio.py /tests/test_analyze_laser_audio.py
COPY docker/test_audio_api.py /tests/test_audio_api.py
RUN PYTHONPATH=/usr/local/bin python3 -m unittest discover -s /tests
COPY docker/strip_rootfs.py /strip_rootfs.py
RUN python3 /strip_rootfs.py

# Shell-less runtime: Python, ffmpeg and the analyzer; no busybox or apk.
FROM scratch
COPY --from=build /rootfs/ /
ENV PATH=/usr/local/bin:/usr/bin:/bin \
    LANG=C.UTF-8
RUN ["python3", "-c", "import shutil, subprocess, sys; assert shutil.which('sh') is None; subprocess.run(['ffprobe', '-version'], check=True, stdout=subprocess.DEVNULL)"]
USER 65532:65532
ENTRYPOINT ["python3", "/usr/local/bin/analyze_laser_audio.py"]
