"""Generated Python/dynamic RTC boundary, using the Rust witness's real SFU."""

import asyncio
import importlib
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


WITNESS_TIMEOUT = 25
CLEANUP_TIMEOUT = 10


async def witness(endpoint, token, reader_token, catalog_token, room, package):
    core = importlib.import_module(f"{package}.pulsebeam_agent_core")
    native = importlib.import_module(f"{package}.pulsebeam_agent_native")
    agent = native.Agent(
        core.AgentConfig(
            endpoint=endpoint,
            token=token,
            retry=core.RetryPolicy(
                initial_delay_ms=100, maximum_delay_ms=1000, maximum_attempts=2
            ),
            log_level=core.LogLevel.WARN,
        )
    )
    reader = native.Agent(core.AgentConfig(
        endpoint=endpoint, token=reader_token,
        retry=core.RetryPolicy(
            initial_delay_ms=100, maximum_delay_ms=1000, maximum_attempts=2,
        ),
        log_level=core.LogLevel.WARN,
    ))
    catalog_agent = native.Agent(core.AgentConfig(
        endpoint=endpoint, token=catalog_token,
        retry=core.RetryPolicy(
            initial_delay_ms=100, maximum_delay_ms=1000, maximum_attempts=2,
        ),
        log_level=core.LogLevel.WARN,
    ))
    async def joined(owner):
        updates = owner.updates()
        try:
            while True:
                state = await updates.next()
                assert state is not None, "Agent closed before admission"
                assert state.status != core.AgentStatus.FAILED, state.error
                if state.status == core.AgentStatus.JOINED:
                    assert state.room == room
                    return
        finally:
            updates.close()

    watch = catalog_agent.room(room).watch()
    watch_updates = watch.updates()

    async def exercise():
        assert agent.state().status == core.AgentStatus.IDLE
        assert agent.state().room is None and agent.state().desired_room is None
        assert reader.state().status == core.AgentStatus.IDLE
        assert reader.state().room is None and reader.state().desired_room is None
        initial = await watch_updates.next()
        assert initial.status == core.WatchStatus.LOADING and initial.page is None

        async def catalog_page(predicate):
            while True:
                state = await watch_updates.next()
                assert state is not None and state.error is None, state
                if state.page is not None and predicate(state.page.participants()):
                    assert state.status == core.WatchStatus.LIVE
                    return state

        # Observe Loading before joining. Admission and page delivery are distinct
        # events, bounded by the witness watchdog rather than a wall-clock SLA.
        catalog_agent.join(room)
        await joined(catalog_agent)
        first_page = await catalog_page(lambda participants: any(
            participant.id == "publisher" and any(
                publication.track_id == "production-camera" and publication.kind.is_VIDEO()
                for publication in participant.publications
            ) for participant in participants
        ) and any(
            participant.id == "foreign-catalog" and not participant.publications
            for participant in participants
        ))
        assert not first_page.page.has_more() and not first_page.page.next_cursor()
        first_entries = first_page.page.participants()
        assert all(participant.id != "foreign" for participant in first_entries)
        publisher_entry = next(entry for entry in first_entries if entry.id == "publisher")
        assert not hasattr(publisher_entry, "video")

        async def settled_page(view):
            updates = view.updates()
            try:
                while True:
                    state = await updates.next()
                    assert state is not None
                    if state.status != core.WatchStatus.LOADING:
                        return state
            finally:
                updates.close()
                await view.close()

        catalog_room = catalog_agent.room(room)
        head = await settled_page(catalog_room.watch(core.WatchConfig(
            limit=1, cursor=b"",
        )))
        assert head.status == core.WatchStatus.LIVE and head.page.has_more()
        assert len(head.page.participants()) == 1
        cursor = bytes(head.page.next_cursor())
        assert cursor and head.page.cursor_expires_at_unix_seconds() == 0  # Bound to the view, not wall time.
        tail = await settled_page(catalog_room.watch(core.WatchConfig(limit=2, cursor=cursor)))
        assert tail.status == core.WatchStatus.LIVE and len(tail.page.participants()) == 1
        assert not tail.page.has_more() and not tail.page.next_cursor()
        assert {head.page.participants()[0].id, tail.page.participants()[0].id} == {
            "foreign-catalog", "publisher",
        }

        data = agent.data("foreign-bytes").publish()
        room_cursor = reader.room(room).data(core.TrackFilter(track_id="foreign-bytes")).subscribe()
        participant_cursor = reader.room(room).participant("foreign").data(
            "foreign-bytes").subscribe()
        reader.join(room)
        camera = await agent.create_video_input(native.VideoSourceConfig(
            encodings=[native.Encoding(
                rid=None, scale_down_by=1, max_bitrate_bps=None,
                max_framerate=None, temporal_layers=1,
            )], dependency_descriptor=True,
        ))
        publication = agent.video("foreign-camera").publish()
        _pipe = camera.pipe_to(publication)
        agent.join(room)
        await asyncio.gather(joined(agent), joined(reader))
        changed_page = await catalog_page(lambda participants: any(
            participant.id == "foreign" and
            {publication.track_id for publication in participant.publications} == {"foreign-camera", "foreign-bytes"}
            for participant in participants
        ))
        assert changed_page.observation_revision > first_page.observation_revision
        stale = await settled_page(catalog_room.watch(core.WatchConfig(limit=1, cursor=cursor)))
        assert stale.status == core.WatchStatus.RESET_REQUIRED and stale.page is None
        assert stale.error.code == core.ErrorCode.CLOSED
        assert first_page.page.participants() == first_entries
        assert changed_page.page.revision() != first_page.page.revision()
        await watch.close()
        final_watch = await watch_updates.next()
        assert final_watch.status == core.WatchStatus.CLOSED and final_watch.page is None
        assert await watch_updates.next() is None
        watch_updates.close()
        address = catalog_room.participant(publisher_entry.id).video("production-camera").subscribe()
        selector = address.state().selector
        assert (selector.room, selector.participant_id, selector.track_id) == (room, "publisher", "production-camera")
        await address.close()
        # The independent data subscriptions below must keep working after watch close.
        setup = bytes([0, 255, 128, 0])

        async def message(cursor, expected, participant_id="foreign"):
            while True:
                event = await cursor.next()
                assert event is not None and event.is_MESSAGE(), event
                assert event.participant_id == participant_id and event.publication_id
                if event.data == expected:
                    return event
                assert event.data == setup, "unexpected ordered data"

        async def establish_live_cursor():
            while True:
                await data.send(setup)
                await asyncio.sleep(0.2)

        # Ordered receive starts at a live frontier, not retained history.
        producer = asyncio.create_task(establish_live_cursor())
        try:
            await asyncio.gather(message(room_cursor, setup), message(participant_cursor, setup))
        finally:
            if producer.done():
                await producer
            else:
                producer.cancel()
                await asyncio.gather(producer, return_exceptions=True)
        payload = bytes([0, 255, 128, 1])
        await data.send(payload)
        room_message, participant_message = await asyncio.gather(
            message(room_cursor, payload), message(participant_cursor, payload),
        )
        assert room_message.data == payload == participant_message.data
        assert room_message.sequence == participant_message.sequence
        assert room_message.delivery == core.DataDelivery.RELIABLE
        assert room_message.track_id == "foreign-bytes"
        old_publication = room_message.publication_id
        await data.close()
        while True:
            failure = await room_cursor.next()
            assert failure is not None and failure.publication_id == old_publication, failure
            if failure.is_SOURCE_FAILED():
                break
            # Setup sends can finish after the observed payload; already queued
            # units still belong to the retired publication, not its replacement.
            assert failure.is_MESSAGE() and failure.data == setup, failure
            assert failure.delivery == core.DataDelivery.RELIABLE
        assert failure.error.code == core.ErrorCode.CONTINUITY_LOST
        try:
            unexpected = await participant_cursor.next()
        except native.NativeError.Operation as error:
            assert error.info.code == core.ErrorCode.CONTINUITY_LOST
        else:
            raise AssertionError(f"reliable exact reader survived publication retirement: {unexpected!r}")
        await participant_cursor.close()

        latest = agent.data("foreign-bytes").publish(
            core.DataPublishOptions(delivery=core.DataDelivery.LATEST))
        updates = latest.updates()
        try:
            while latest.state().execution != core.PublicationExecution.INSTALLED:
                assert await updates.next() is not None
        finally:
            updates.close()

        async def publish_latest():
            while True:
                await latest.send(payload[::-1])
                await asyncio.sleep(0.2)

        producer = asyncio.create_task(publish_latest())
        try:
            replacement = await message(room_cursor, payload[::-1])
            assert replacement.delivery == core.DataDelivery.LATEST
            assert replacement.track_id == "foreign-bytes"
            assert replacement.publication_id != old_publication
        finally:
            producer.cancel()
            await asyncio.gather(producer, return_exceptions=True)
            await room_cursor.close()
            await latest.close()
        assert await room_cursor.next() is None
        await admitted_publication(core, publication)
        exchange = agent.data("foreign-exchange").publish()
        replies = agent.room(room).participant("publisher").data(
            "foreign-exchange").subscribe()

        async def send_until_reply():
            updates = exchange.updates()
            try:
                while exchange.state().execution != core.PublicationExecution.INSTALLED:
                    state = await updates.next()
                    assert state is not None and not state.closed, state
            finally:
                updates.close()
            while True:
                await exchange.send(b"python-bytes-\0\xff")
                await asyncio.sleep(0.2)

        async with asyncio.TaskGroup() as group:
            sender = group.create_task(send_until_reply())
            reply = await message(replies, b"rust-ack:python-bytes-\0\xff", "publisher")
            assert isinstance(reply.sequence, int)
            sender.cancel()
        await replies.close()
        received_interest = agent.room(room).participant("publisher").video("production-camera").subscribe(
            core.VideoObservation(
                visible=True, height=96, min_height=0, min_fps=0, priority=1,
            ),
        )
        received = received_interest.frames()
        frame = await received.next()
        assert isinstance(frame, native.VideoFrame), (
            f"first decoded frame: {frame!r}; agent status: {agent.state().status}; "
            f"subscription: {received_interest.state()}"
        )
        assert isinstance(frame.track, native.NativeReceiverInfo)
        assert frame.track.publication_id and frame.track.mid
        assert isinstance(frame.metadata, native.FrameMetadata)
        pixels = frame.frame
        assert isinstance(pixels, native.I420Frame)
        assert pixels.width == 160 and pixels.height == 96
        assert len(pixels.data) == 160 * 96 + 2 * 80 * 48
        assert isinstance(pixels.timestamp_us, int)
        retained = bytes(pixels.data)
        publication_id = received_interest.state().source_track_id
        assert publication_id
        received.close()
        await received_interest.close()
        assert await received.next() is None
        assert bytes(frame.frame.data) == retained, "owned pixels changed after reader and subscription close"

        # Use a distinct receiver; changing modes on a live native binding is not supported.
        encoded_interest = reader.room(room).video(core.TrackFilter(
            participant_id="publisher", track_id="production-camera",
        )).subscribe()
        admissions = encoded_interest.updates()
        try:
            while True:
                state = await admissions.next()
                assert state is not None and state.error is None, state
                if state.tracks:
                    (entry,) = state.tracks
                    break
            assert (entry.participant_id, entry.track_id, entry.publication_id) == (
                "publisher", "production-camera", publication_id,
            )
            encoded = await entry.track.observe(native.ReceiveMode.ENCODED)
            assert encoded.source_track_id() == publication_id
            try:
                await encoded.request_keyframe()
                while True:
                    update = await encoded.next()
                    assert not update.is_CLOSED()
                    if not update.is_FRAME():
                        continue
                    assert update.frame.track.receiver == encoded.receiver()
                    assert update.frame.track.generation == encoded.generation()
                    assert update.frame.track.mid and update.frame.track.publication_id
                    access_unit = update.frame.frame
                    assert access_unit.is_H264(), access_unit
                    if access_unit.keyframe:
                        payload = bytes(access_unit.payload)
                        assert payload.startswith((b"\x00\x00\x01", b"\x00\x00\x00\x01"))
                        break
            finally:
                await encoded.close()
            assert (await encoded.next()).is_CLOSED()
            assert bytes(access_unit.payload) == payload
            try:
                await encoded.request_keyframe()
            except native.NativeError.Operation as error:
                assert error.info.code == core.ErrorCode.CLOSED
            else:
                raise AssertionError("closed encoded observer accepted keyframe feedback")
        finally:
            admissions.close()
            encoded_interest.close()
        try:
            await entry.track.observe(native.ReceiveMode.ENCODED)
        except native.NativeError.Operation as error:
            assert error.info.code == core.ErrorCode.REPLACED, error
        else:
            raise AssertionError("retired collection admitted an encoded observer")

        interest = agent.room(room).participant("absent-publisher").audio("microphone").subscribe()
        video_preferences = core.VideoObservation(
            visible=True, height=720, min_height=0, min_fps=0, priority=1,
        )
        video_interest = agent.room(room).participant("absent-publisher").video("camera").subscribe(
            video_preferences,
        )
        assert not video_interest.is_closed(), "new foreign video interest is closed"
        video_preferences.visible = False
        await video_interest.configure(video_preferences)
        await video_interest.close()
        assert video_interest.is_closed(), "foreign video interest did not close"
        assert not interest.is_closed(), "video close ended the independent audio interest"
        sibling_audio = agent.room(room).participant("another-publisher").audio("microphone").subscribe()
        await sibling_audio.close()
        assert sibling_audio.state().closed, "second exact audio interest did not close"
        assert not interest.is_closed(), "audio close ended an independent named audio interest"
        waiting_frames = interest.frames()

        async def read_until_audio_close():
            try:
                return await waiting_frames.next()
            except native.NativeError.Operation as error:
                raise AssertionError(
                    f"pending audio read failed: {error.info.code}: {error.info.message}"
                ) from error

        try:
            async with asyncio.TaskGroup() as group:
                waiting = group.create_task(read_until_audio_close())
                await asyncio.sleep(0)
                assert not waiting.done(), "absent source returned a frame or terminated"
                await interest.close()
                assert await waiting is None
        finally:
            waiting_frames.close()
        assert interest.is_closed(), "foreign audio interest did not close"
        try:
            await interest.observe(native.ReceiveMode.DECODED)
        except native.NativeError.Operation as error:
            assert error.info.code == core.ErrorCode.CLOSED
        else:
            raise AssertionError("closed foreign audio interest admitted an observation")
        first = await camera.capture_time_us()
        second = await camera.capture_time_us()
        assert 0 < first <= second, "invalid native capture clock"
        await camera.submit(
            native.InputFrame.I420(
                frame=native.I420Frame(
                    width=160, height=96, timestamp_us=second,
                    data=bytes([180]) * (160 * 96) + bytes([90]) * (80 * 48)
                    + bytes([180]) * (80 * 48),
                    rotation_degrees=0,
                )
            )
        )
        # Submission proves ABI/native admission, not encode or remote delivery.
        await publication.close()
        assert publication.is_closed() and not camera.is_closed(), "publication close stopped producer"
        await camera.close()
        assert camera.is_closed(), "producer close did not retire input"
        await agent.close()
        assert agent.state().status == core.AgentStatus.CLOSED
        assert agent.statistics() is None, "foreign native graph not retired"

    async def close_catalog():
        try:
            await watch.close()
        finally:
            watch_updates.close()
            await catalog_agent.close()

    try:
        async with asyncio.timeout(WITNESS_TIMEOUT):
            await exercise()
    finally:
        closes = {
            "publisher": asyncio.create_task(agent.close()),
            "reader": asyncio.create_task(reader.close()),
            "catalog watch and agent": asyncio.create_task(close_catalog()),
        }
        _, pending = await asyncio.wait(closes.values(), timeout=CLEANUP_TIMEOUT)
        for task in pending:
            task.cancel()
        results = await asyncio.gather(*closes.values(), return_exceptions=True)
        if pending:
            names = ", ".join(name for name, task in closes.items() if task in pending)
            raise TimeoutError(f"installed Python consumer cleanup timed out: {names}")
        for name, result in zip(closes, results, strict=True):
            if isinstance(result, BaseException):
                raise RuntimeError(f"installed Python consumer cleanup failed: {name}") from result

    print("installed Python synchronous Agent/dynamic RTC/real SFU/live catalog/owned binary data/independent source/named media close PASS")


async def admitted_publication(core, publication):
    updates = publication.updates()
    try:
        while True:
            state = await updates.next()
            assert state is not None and not state.closed, "publication closed before admission"
            assert state.admission.status != core.PublicationAdmissionStatus.REJECTED, state.admission
            if state.admission.status == core.PublicationAdmissionStatus.ADMITTED:
                return state.admission
    finally:
        updates.close()


def active_codecs(agent, generation, expected, receiver_mid=None):
    stats = agent.statistics()
    if stats is None or stats.generation != generation:
        return False
    reports = json.loads(stats.report_json)
    receiving = receiver_mid is not None
    direction = "inbound-rtp" if receiving else "outbound-rtp"
    kind, = {mime.split("/")[0] for mime, _ in expected}
    if kind == "audio":
        counter = "totalSamplesReceived" if receiving else "packetsSent"
    else:
        counter = "framesDecoded" if receiving else "framesEncoded"
    streams = [
        row for row in reports
        if row["type"] == direction and row.get("kind") == kind and row.get(counter, 0) > 0
        and (not receiving or row.get("mid") == receiver_mid)
    ]
    if len(streams) < len(expected):
        return False
    assert len({stream["mid"] for stream in streams}) == len(streams) == len(expected), streams
    by_id = {row["id"]: row for row in reports}
    assert len(by_id) == len(reports), "ambiguous RTC statistics ID"
    observed = set()
    for stream in streams:
        codec = by_id[stream["codecId"]]
        assert codec["type"] == "codec", codec
        mime = codec["mimeType"].lower()
        transport = by_id[stream["transportId"]]
        pair = by_id[transport["selectedCandidatePairId"]]
        local = by_id[pair["localCandidateId"]]
        remote = by_id[pair["remoteCandidateId"]]
        assert transport["dtlsState"] == "connected" and transport["tlsVersion"] == "FEFC", transport
        assert transport["dtlsCipher"] == "TLS_AES_128_GCM_SHA256", transport
        assert transport["srtpCipher"] == "SRTP_AEAD_AES_256_GCM", transport
        protocol = os.environ.get("PULSEBEAM_NATIVE_ICE_PROTOCOL", "udp")
        assert pair["state"] == "succeeded" and local["protocol"] == remote["protocol"] == protocol, (pair, local, remote)
        if kind == "audio":
            assert codec["clockRate"] == 48000, codec
            observed.add((mime, None))
        else:
            assert codec["clockRate"] == 90000, codec
            observed.add((mime, (stream["frameWidth"], stream["frameHeight"])))
            required = {"video/h264": "packetization-mode=1", "video/av1": "profile=0"}[mime]
            assert required in [field.strip() for field in codec["sdpFmtpLine"].split(";")], codec
        size = "" if kind == "audio" else f"{stream['frameWidth']}x{stream['frameHeight']} "
        print(f"Native {direction} generation={generation} mid={stream['mid']} {counter}={stream[counter]} {size}"
              f"{codec['mimeType']} {codec['clockRate']} {codec.get('sdpFmtpLine', '')} "
              f"{local['protocol']} {transport['tlsVersion']} {transport['dtlsCipher']} {transport['srtpCipher']}",
              file=sys.stderr)
    assert observed == expected, observed
    return True


async def publish_live(camera_mime, endpoint, token, room, package):
    core = importlib.import_module(f"{package}.pulsebeam_agent_core")
    native = importlib.import_module(f"{package}.pulsebeam_agent_native")
    agent = native.Agent(core.AgentConfig(
        endpoint=endpoint, token=token, log_level=core.LogLevel.WARN,
        retry=core.RetryPolicy(
            initial_delay_ms=100, maximum_delay_ms=1000, maximum_attempts=2,
        ),
    ))
    video_config = native.VideoSourceConfig(
        encodings=[native.Encoding(
            rid=None, scale_down_by=1, max_bitrate_bps=None,
            max_framerate=None, temporal_layers=1,
        )], dependency_descriptor=True,
    )
    camera = await agent.create_video_input(video_config)
    av1 = core.VideoPublishOptions(enabled=True, codec=core.VideoCodec.AV1)
    publisher = agent.video("camera")
    publication = publisher.publish(av1) if camera_mime == "video/av1" else publisher.publish()
    _pipe = camera.pipe_to(publication)
    screen = await agent.create_video_input(video_config)
    slides = agent.video("screen").publish(av1)
    _screen_pipe = screen.pipe_to(slides)
    microphone = await agent.create_audio_input()
    audio = agent.audio("microphone").publish()
    _audio_pipe = microphone.pipe_to(audio)
    data = agent.data("frame-events").publish()
    agent.join(room)

    async def installed_data():
        updates = data.updates()
        try:
            while True:
                state = await updates.next()
                assert state is not None and not state.closed, "DATA publication closed before installation"
                assert state.admission != core.PublicationAdmissionStatus.REJECTED, state.error
                assert state.execution != core.PublicationExecution.FAILED, state.execution_error
                if state.execution == core.PublicationExecution.INSTALLED:
                    return
        finally:
            updates.close()

    camera_admission, screen_admission, audio_admission, _ = await asyncio.gather(
        admitted_publication(core, publication), admitted_publication(core, slides),
        admitted_publication(core, audio), installed_data(),
    )
    assert camera_admission.publication_id and camera_admission.effective_format.mime_type == camera_mime
    assert screen_admission.publication_id and screen_admission.effective_format.mime_type == "video/av1"
    assert camera_admission.publication_id != screen_admission.publication_id
    assert audio_admission.publication_id and audio_admission.effective_format.mime_type == "audio/opus"
    assert camera_admission.connection_generation == screen_admission.connection_generation
    assert camera_admission.connection_generation == audio_admission.connection_generation

    sent_audio = False

    async def tone():
        nonlocal sent_audio
        sample_rate = 48_000
        samples = [round(8000 * math.sin(2 * math.pi * 1000 * index / sample_rate)) for index in range(480)]
        timestamp = await microphone.capture_time_us()
        while True:
            await microphone.submit(native.InputFrame.PCM(frame=native.PcmFrame(
                sample_rate_hz=sample_rate, channels=1, samples=samples, timestamp_us=timestamp,
            )))
            timestamp += 10_000
            if not sent_audio:
                sent_audio = active_codecs(agent, audio_admission.connection_generation, {("audio/opus", None)})
            await asyncio.sleep(0.01)

    encoded = False

    async def frames():
        nonlocal encoded
        while True:
            await camera.submit(native.InputFrame.I420(frame=native.I420Frame(
                width=160, height=96, timestamp_us=await camera.capture_time_us(),
                data=bytes([180]) * (160 * 96) + bytes([90]) * (80 * 48)
                + bytes([180]) * (80 * 48), rotation_degrees=0,
            )))
            await screen.submit(native.InputFrame.I420(frame=native.I420Frame(
                width=192, height=128, timestamp_us=await screen.capture_time_us(),
                data=bytes([64]) * (192 * 128) + bytes([128]) * (192 * 64), rotation_degrees=0,
            )))
            if not encoded:
                encoded = active_codecs(agent, camera_admission.connection_generation, {
                    (camera_mime, (160, 96)), ("video/av1", (192, 128)),
                })
            await asyncio.sleep(1 / 30)

    async def records():
        sequence = 0
        while True:
            timestamp = -9_007_199_254_740_993 + sequence
            header = bytes([0, 255, 128]) + timestamp.to_bytes(8, "little", signed=True)
            maximum = sequence % 30 == 0
            size = 65_536 - len(header) if maximum else 2048
            record = header + bytes((i ^ (i >> 8) ^ sequence) & 255 for i in range(size))
            # Offer the successor immediately after a maximum record. Admission
            # precedes the last fragment leaving the one-record sender.
            refusals = 0
            async with asyncio.timeout(2):
                while True:
                    try:
                        await data.send(record)
                        break
                    except native.NativeError.Operation as error:
                        if error.info.code != core.ErrorCode.CAPACITY_EXCEEDED:
                            raise AssertionError(
                                f"Native DATA {sequence}: {error.info.code}: {error.info.message}"
                            ) from error
                        refusals += 1
                        await asyncio.sleep(1 / 30)
            if refusals:
                print(f"Native DATA admitted sequence={sequence} capacity_refusals={refusals}", file=sys.stderr)
            sequence += 1
            if not maximum:
                await asyncio.sleep(1 / 30)

    pumps = [asyncio.create_task(pump()) for pump in (frames, tone, records)]
    stop = asyncio.create_task(asyncio.to_thread(sys.stdin.readline))
    try:
        done, _ = await asyncio.wait([*pumps, stop], return_when=asyncio.FIRST_COMPLETED)
        for task in done:
            task.result()
        assert encoded, "missing active Native camera or screen RTC statistics"
        assert sent_audio, "missing active Native microphone RTC statistics"
        assert stop.result().split() == [
            "stop", camera_admission.publication_id, screen_admission.publication_id, audio_admission.publication_id,
        ]
    finally:
        for pump in pumps:
            pump.cancel()
        await asyncio.gather(*pumps, return_exceptions=True)
        await publication.close()
        await slides.close()
        await audio.close()
        await camera.close()
        await screen.close()
        await microphone.close()
        await agent.close()


async def record_recovery(camera_mime, endpoint, token, room, package):
    core = importlib.import_module(f"{package}.pulsebeam_agent_core")
    native = importlib.import_module(f"{package}.pulsebeam_agent_native")
    agent = native.Agent(core.AgentConfig(
        endpoint=endpoint, token=token,
        retry=core.RetryPolicy(
            initial_delay_ms=100, maximum_delay_ms=1000, maximum_attempts=2,
        ),
        log_level=core.LogLevel.WARN,
    ))
    owner = agent.room(room).video(core.TrackFilter(track_id="camera")).subscribe()
    updates = owner.updates()
    publisher = agent.room(room).participant("collection-publisher")
    slides = publisher.video("screen").subscribe()
    screen_frames = slides.frames()
    microphone = publisher.audio("microphone").subscribe()
    audio_frames = microphone.frames()
    events = publisher.data("frame-events").subscribe()

    async def message():
        event = await events.next()
        assert event is not None and event.is_MESSAGE(), event
        assert (event.participant_id, event.track_id) == ("collection-publisher", "frame-events")
        assert event.delivery == core.DataDelivery.RELIABLE
        assert event.publication_id and event.publication_id == events.state().source_track_id
        return event

    async def maximum_record(previous):
        while True:
            event = await message()
            assert event.publication_id == previous.publication_id
            assert event.sequence == previous.sequence + 1
            if event.data != previous.data:
                break
            previous = event
        assert event.data == bytes((i ^ (i >> 8)) & 255 for i in range(65_536))
        print(f"Native DATA received bytes={len(event.data)} sequence={event.sequence}", file=sys.stderr)

    async def tone():
        while (value := await audio_frames.next()) is not None:
            assert value.channels in (1, 2)
            samples = value.samples[::value.channels]
            # Measure the 800 Hz component over a full 10 ms of decoded PCM.
            assert len(samples) * 100 == value.sample_rate_hz > 0
            power = sum(x * x for x in samples)
            if power < len(samples) * 100**2:
                continue
            step = 2 * math.pi * 800 / value.sample_rate_hz
            re = sum(x * math.cos(step * i) for i, x in enumerate(samples))
            im = sum(x * math.sin(step * i) for i, x in enumerate(samples))
            fraction = 2 * (re * re + im * im) / (power * len(samples))
            if fraction > 0.6 and active_codecs(
                agent, value.track.generation, {("audio/opus", None)}, value.track.mid,
            ):
                print(f"Native PCM rate={value.sample_rate_hz} channels={value.channels} "
                      f"800Hz energy fraction={fraction:.3f}", file=sys.stderr)
                return value.track
        raise AssertionError("segment ended before decoded 800 Hz microphone audio")

    async def entry():
        while (state := await updates.next()) is not None:
            assert state.status != core.CollectionStatus.REJECTED, state.error
            if state.tracks:
                assert len(state.tracks) == 1
                track = state.tracks[0]
                assert (track.participant_id, track.track_id) == ("collection-publisher", "camera")
                return track
        raise AssertionError("collection ended before a usable entry")

    async def picture(frames, size, low, high, mime=None):
        while (value := await frames.next()) is not None:
            pixels = value.frame
            assert (pixels.width, pixels.height) == size
            luma = pixels.data[pixels.width * (pixels.height // 2) + pixels.width // 2]
            if low < luma < high:
                # The RTC track ID is not the control-plane publication ID.
                if mime and not active_codecs(agent, value.track.generation, {(mime, size)}, value.track.mid):
                    continue
                return value.track
        raise AssertionError("segment ended before its expected decoded frame")

    async def command(kind):
        line = (await asyncio.to_thread(sys.stdin.readline)).strip().split(maxsplit=1)
        assert line and line[0] == kind, (kind, line)
        return line[1] if len(line) == 2 else None

    frames = None
    try:
        agent.join(room)
        first = await asyncio.wait_for(entry(), timeout=10)
        frames = first.track.frames()
        camera_size = (320, 180)
        receiver, screen, audio, announcement = await asyncio.wait_for(asyncio.gather(
            picture(frames, camera_size, 15, 110, camera_mime),
            picture(screen_frames, (192, 128), 110, 155, "video/av1"),
            tone(),
            message(),
        ), timeout=8)
        assert announcement.data == first.publication_id.encode()
        assert receiver.generation == screen.generation == audio.generation
        assert len({receiver.receiver, screen.receiver, audio.receiver}) == 3
        assert len({receiver.mid, screen.mid, audio.mid}) == 3
        source = slides.state()
        assert source.source_format.mime_type == "video/av1" and source.source_track_id
        voice = microphone.state()
        assert voice.source_format.mime_type == "audio/opus" and voice.source_track_id
        print(f"segment 1 {first.publication_id} {source.source_track_id} {voice.source_track_id}", flush=True)
        swapped, _ = await asyncio.wait_for(asyncio.gather(
            picture(frames, camera_size, 160, 256), maximum_record(announcement),
        ), timeout=8)
        await events.close()
        assert (swapped.generation, swapped.receiver, swapped.mid) == (receiver.generation, receiver.receiver, receiver.mid)
        audio_frames.close()
        await microphone.close()
        screen_frames.close()
        await slides.close()
        print("input swapped", flush=True)
        agent.renew(await command("withdraw"))
        async def end_segment():
            while await frames.next() is not None:
                pass
        await asyncio.wait_for(end_segment(), timeout=8)
        frames.close()
        try:
            first.track.frames()
        except native.NativeError.Operation as error:
            assert error.info.code == core.ErrorCode.REPLACED
        else:
            raise AssertionError("retired capability opened a new frame reader")
        print("segment ended", flush=True)
        agent.renew(await command("readmit"))
        updates.close()
        updates = owner.updates()
        # Renew is asynchronous: the current snapshot can still be rejected.
        while (state := await asyncio.wait_for(updates.next(), timeout=8)) is not None:
            if state.tracks:
                break
        assert state and len(state.tracks) == 1
        successor = state.tracks[0]
        assert successor.publication_id == first.publication_id
        frames = successor.track.frames()
        resumed = await asyncio.wait_for(picture(frames, camera_size, 160, 256), timeout=8)
        assert resumed.generation == receiver.generation and resumed.receiver != receiver.receiver
        print(f"segment 2 {successor.publication_id}", flush=True)
        await command("stop")
    finally:
        if frames is not None:
            frames.close()
        await events.close()
        audio_frames.close()
        await microphone.close()
        screen_frames.close()
        await slides.close()
        updates.close()
        owner.close()
        await agent.close()


def main():
    if len(sys.argv) == 7 and sys.argv[1] == "--witness":
        package = importlib.import_module("pulsebeam_agent")
        assert Path(package.__file__).is_relative_to("/opt/lib/python3.12/site-packages")
        asyncio.run(witness(*sys.argv[2:7], package.__name__))
        return

    from installer import install
    from installer.destinations import SchemeDictionaryDestination
    from installer.sources import WheelFile

    wheels = list(Path(os.environ["PULSEBEAM_NATIVE_WHEEL"]).resolve(strict=True).glob("*.whl"))
    if len(wheels) != 1:
        raise RuntimeError(f"expected one native agent wheel, got {wheels}")
    with tempfile.TemporaryDirectory(prefix="native-foreign-") as temporary:
        site = Path(temporary) / "site"
        destination = SchemeDictionaryDestination(
            {key: str(site) for key in ("purelib", "platlib", "headers", "scripts", "data")},
            interpreter=sys.executable,
            script_kind="posix",
        )
        with WheelFile.open(wheels[0]) as wheel:
            install(wheel, destination, additional_metadata={"INSTALLER": b"pulsebeam-conformance"})
        baseline = os.environ.get("PULSEBEAM_BASELINE_ROOT")
        if baseline:
            shutil.copyfile(__file__, Path(temporary) / "witness.py")
            shutil.copyfile(os.environ["PULSEBEAM_BASELINE_CA_FILE"], Path(temporary) / "ca.pem")
            python_root = Path(sys.executable).resolve().parent.parent
            subprocess.run([
                "/usr/bin/bwrap", "--die-with-parent", "--ro-bind", baseline, "/", "--dev", "/dev", "--proc", "/proc",
                "--ro-bind", temporary, "/home", "--ro-bind", str(python_root), "/opt",
                "--ro-bind", str(site), "/opt/lib/python3.12/site-packages", "--chdir", "/home",
                "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                "--setenv", "SSL_CERT_FILE", "/home/ca.pem", "--",
                "/opt/bin/python3.12", "/home/witness.py", "--witness", *sys.argv[1:],
            ], check=True, timeout=WITNESS_TIMEOUT + CLEANUP_TIMEOUT + 5)
        else:
            sys.path.insert(0, str(site))
            package = importlib.import_module("pulsebeam_agent")
            assert Path(package.__file__).is_relative_to(site)
            if len(sys.argv) == 6 and sys.argv[1] == "--publish":
                asyncio.run(asyncio.wait_for(publish_live(*sys.argv[2:], package.__name__), timeout=30))
            elif len(sys.argv) == 6 and sys.argv[1] == "--record-recovery":
                asyncio.run(record_recovery(*sys.argv[2:], package.__name__))
            else:
                asyncio.run(witness(*sys.argv[1:6], package.__name__))


if __name__ == "__main__":
    main()
