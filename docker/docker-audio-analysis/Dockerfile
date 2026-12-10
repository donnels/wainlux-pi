FROM docker.io/library/python@sha256:612257d84643cd0004760235eac1b33ca0b4b7d45910a9644033020e9a316487

RUN apk add --no-cache ffmpeg=9.1-r0 \
    && pip uninstall -y pip \
    && rm -rf /usr/local/lib/python*/ensurepip

COPY docker/analyze_laser_audio.py /usr/local/bin/analyze_laser_audio.py
COPY docker/timeline.js /usr/local/bin/timeline.js
COPY docker/audio_api.py /usr/local/bin/audio_api.py
COPY docker/test_analyze_laser_audio.py /tests/test_analyze_laser_audio.py
COPY docker/test_audio_api.py /tests/test_audio_api.py
RUN PYTHONPATH=/usr/local/bin python3 -m unittest discover -s /tests
ENTRYPOINT ["python3", "/usr/local/bin/analyze_laser_audio.py"]
