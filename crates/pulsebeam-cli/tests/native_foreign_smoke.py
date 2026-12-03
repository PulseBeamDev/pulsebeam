"""Generated Python/dynamic RTC boundary, using the Rust witness's real SFU."""

import asyncio
import importlib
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
        assert initial.status == core.WatchStatus.LOADING and initial.participants is None

        async def catalog_page(predicate):
            while True:
                state = await watch_updates.next()
                assert state is not None and state.error is None, state
                if state.participants is not None and predicate(state.participants):
                    assert state.status == core.WatchStatus.LIVE
                    return state

        # Observe Loading before joining. Admission and page delivery are distinct
        # events, bounded by the witness watchdog rather than a wall-clock SLA.
        catalog_agent.join(room)
        await joined(catalog_agent)
        first_page = await catalog_page(lambda participants: any(
            participant.id() == "publisher" and any(
                publication.track_id == "production-camera" and publication.kind.is_VIDEO()
                for publication in participant.tracks()
            ) for participant in participants
        ) and any(
            participant.id() == "foreign-catalog" and not participant.tracks()
            for participant in participants
        ))
        assert not first_page.has_more and not first_page.next_cursor
        assert all(participant.id() != "foreign" for participant in first_page.participants)
        publisher_entry = next(entry for entry in first_page.participants if entry.id() == "publisher")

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
        assert head.status == core.WatchStatus.LIVE and head.has_more
        assert len(head.participants) == 1
        cursor = bytes(head.next_cursor)
        assert cursor and head.cursor_expires_at_unix_seconds > 0
        tail, wrong_scope = await asyncio.gather(
            settled_page(catalog_room.watch(core.WatchConfig(limit=1, cursor=cursor))),
            settled_page(catalog_room.watch(core.WatchConfig(limit=2, cursor=cursor))),
        )
        assert tail.status == core.WatchStatus.LIVE and len(tail.participants) == 1
        assert not tail.has_more and not tail.next_cursor
        assert {head.participants[0].id(), tail.participants[0].id()} == {
            "foreign-catalog", "publisher",
        }
        assert wrong_scope.status == core.WatchStatus.FAILED and wrong_scope.participants is None
        assert wrong_scope.error.code == core.ErrorCode.INVALID_ARGUMENT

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
            participant.id() == "foreign" and
            {publication.track_id for publication in participant.tracks()} == {"foreign-camera", "foreign-bytes"}
            for participant in participants
        ))
        assert changed_page.observation_revision > first_page.observation_revision
        assert all(participant.id() != "foreign" for participant in first_page.participants)
        await watch.close()
        final_watch = await watch_updates.next()
        assert final_watch.status == core.WatchStatus.CLOSED and final_watch.participants is None
        assert await watch_updates.next() is None
        watch_updates.close()
        address = publisher_entry.video("production-camera").subscribe()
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
                return
    finally:
        updates.close()


async def publish_live(endpoint, token, room, package):
    core = importlib.import_module(f"{package}.pulsebeam_agent_core")
    native = importlib.import_module(f"{package}.pulsebeam_agent_native")
    agent = native.Agent(core.AgentConfig(
        endpoint=endpoint, token=token, log_level=core.LogLevel.WARN,
        retry=core.RetryPolicy(
            initial_delay_ms=100, maximum_delay_ms=1000, maximum_attempts=2,
        ),
    ))
    camera = await agent.create_video_input(native.VideoSourceConfig(
        encodings=[native.Encoding(
            rid=None, scale_down_by=1, max_bitrate_bps=None,
            max_framerate=None, temporal_layers=1,
        )], dependency_descriptor=True,
    ))
    publication = agent.video("camera").publish()
    _pipe = camera.pipe_to(publication)
    microphone = await agent.create_audio_input()
    audio = agent.audio("microphone").publish()
    _audio_pipe = microphone.pipe_to(audio)
    capture_clock = core.CaptureClock(id="frame-events", epoch=1)
    data = agent.data("frame-events").publish(core.DataPublishOptions(capture_clock=capture_clock))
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

    await asyncio.gather(
        admitted_publication(core, publication), admitted_publication(core, audio), installed_data(),
    )

    async def tone():
        sample_rate = 48_000
        samples = [round(8000 * math.sin(2 * math.pi * 1000 * index / sample_rate)) for index in range(480)]
        timestamp = await microphone.capture_time_us()
        while True:
            await microphone.submit(native.InputFrame.PCM(frame=native.PcmFrame(
                sample_rate_hz=sample_rate, channels=1, samples=samples, timestamp_us=timestamp,
            )))
            timestamp += 10_000
            await asyncio.sleep(0.01)

    async def frames():
        sequence = 0
        while True:
            await camera.submit(native.InputFrame.I420(frame=native.I420Frame(
                width=160, height=96, timestamp_us=await camera.capture_time_us(),
                data=bytes([180]) * (160 * 96) + bytes([90]) * (80 * 48)
                + bytes([180]) * (80 * 48), rotation_degrees=0,
            )))
            options = core.DataSendOptions(captured_at=core.CaptureTimestamp(
                clock=capture_clock,
                nanos=-9_007_199_254_740_993 + sequence,
                uncertainty_ns=0,
            ))
            await data.send(bytes([0, 255, 128]) + sequence.to_bytes(8, "little"), options)
            sequence += 1
            # Live source cadence, not a retry of an accepted frame or payload.
            await asyncio.sleep(1 / 30)

    pumps = [asyncio.create_task(frames()), asyncio.create_task(tone())]
    stop = asyncio.create_task(asyncio.to_thread(sys.stdin.readline))
    try:
        done, _ = await asyncio.wait([*pumps, stop], return_when=asyncio.FIRST_COMPLETED)
        for task in done:
            task.result()
    finally:
        for pump in pumps:
            pump.cancel()
        await asyncio.gather(*pumps, return_exceptions=True)
        await publication.close()
        await audio.close()
        await camera.close()
        await microphone.close()
        await agent.close()


async def record_recovery(endpoint, token, room, package):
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

    async def entry():
        while (state := await updates.next()) is not None:
            assert state.status != core.CollectionStatus.REJECTED, state.error
            if state.tracks:
                assert len(state.tracks) == 1
                track = state.tracks[0]
                assert (track.participant_id, track.track_id) == ("collection-publisher", "camera")
                return track
        raise AssertionError("collection ended before a usable entry")

    async def picture(frames, bright):
        while (value := await frames.next()) is not None:
            pixels = value.frame
            luma = pixels.data[pixels.width * (pixels.height // 2) + pixels.width // 2]
            marked = luma > 160 if bright else 15 < luma < 110
            if marked:
                return value.track.receiver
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
        receiver = await asyncio.wait_for(picture(frames, False), timeout=8)
        print(f"segment 1 {first.publication_id}", flush=True)
        assert await asyncio.wait_for(picture(frames, True), timeout=8) == receiver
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
        assert await asyncio.wait_for(picture(frames, True), timeout=8) != receiver
        print(f"segment 2 {successor.publication_id}", flush=True)
        await command("stop")
    finally:
        if frames is not None:
            frames.close()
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
            if len(sys.argv) == 5 and sys.argv[1] == "--publish":
                asyncio.run(asyncio.wait_for(publish_live(sys.argv[2], sys.argv[3], sys.argv[4], package.__name__), timeout=30))
            elif len(sys.argv) == 5 and sys.argv[1] == "--record-recovery":
                asyncio.run(record_recovery(sys.argv[2], sys.argv[3], sys.argv[4], package.__name__))
            else:
                asyncio.run(witness(*sys.argv[1:6], package.__name__))


if __name__ == "__main__":
    main()
