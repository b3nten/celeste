use super::*;
use crate::tests::{endpoint, voice_socket};
use celeste_protocol::voice::{decode_input, encode_output};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

fn control(event: Event) -> Message {
    Message::Text(serde_json::to_string(&event).unwrap().into())
}

// Run the real background driver and playback worker against a mock peer and
// the same renderer used by the native audio callback. No device permissions.
#[tokio::test]
async fn voice_drives_duplex_and_acknowledges_only_after_render() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (listener, client) = endpoint().await;
        let address = client.0.clone();
        let peer = tokio::spawn(async move {
            let mut socket = voice_socket(&listener, &address).await;
            let wire = socket.next().await.unwrap().unwrap();
            let Command::Open { options } = serde_json::from_str(wire.to_text().unwrap()).unwrap()
            else {
                panic!()
            };
            assert!(options.audio_input && options.audio_output);
            socket
                .send(control(Event::Ready { tools: vec![] }))
                .await
                .unwrap();
            socket
        });
        let mut assistant = client.assistant().voice().connect().await.unwrap();
        let mut ws = peer.await.unwrap();
        let shared = Arc::new(Shared::default());
        let (output, mut renderer) =
            Playback::open(44100, 48000, shared.generation.clone()).unwrap();
        let (handle, mut device, worker) = pair(shared, output, true);
        let (mic, frames) = mpsc::channel(4);
        let (accept, accepted) = oneshot::channel();
        device.mic = Some(frames);
        device.accept = Some(accept);
        assistant
            .port
            .as_ref()
            .unwrap()
            .attach
            .send(device)
            .await
            .unwrap();
        accepted.await.unwrap().unwrap();
        let worker = thread::spawn(move || worker.run());
        for muted in [true, false] {
            if muted {
                handle.mute();
            } else {
                handle.unmute();
            }
            mic.send(vec![0.5; INPUT_SAMPLES]).await.unwrap();
            let frame = ws.next().await.unwrap().unwrap();
            assert_eq!(
                decode_input(&frame.into_data()).unwrap(),
                vec![if muted { 0. } else { 0.5 }; INPUT_SAMPLES]
            );
        }
        handle.pause();
        ws.send(control(Event::ResponseStarted { id: 1 }))
            .await
            .unwrap();
        ws.send(Message::Binary(
            encode_output(1, &[0.3; 512]).unwrap().into(),
        ))
        .await
        .unwrap();
        ws.send(control(Event::SegmentEnd { id: 1, segment: 1 }))
            .await
            .unwrap();
        ws.send(control(Event::Done { id: 1 })).await.unwrap();
        let mut output = [1.0f32; 1024];
        renderer.render(&mut output, 1);
        assert_eq!(output, [0.; 1024]);
        assert!(
            tokio::time::timeout(Duration::from_millis(60), ws.next())
                .await
                .is_err()
        );
        handle.resume();
        loop {
            renderer.render(&mut output, 1);
            if output.iter().any(|s| *s != 0.) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // No event cursor was polled to deliver the acknowledgement.
        let ack = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Command>(ack.to_text().unwrap()).unwrap(),
            Command::Played { id: 1, segment: 1 }
        );
        let mut report = false;
        loop {
            renderer.render(&mut output, 1);
            match assistant.next().await.unwrap().unwrap() {
                AssistantEvent::Timing(text) => report = text.contains("1/1 segments acknowledged"),
                AssistantEvent::PlaybackFinished { id: 1 } => break,
                _ => {}
            }
        }
        assert!(report);
        drop(handle);
        let interrupt = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Command>(interrupt.to_text().unwrap()).unwrap(),
            Command::Interrupt
        );
        assert!(!assistant.is_closed());
        assistant.close().await;
        worker.join().unwrap();
    })
    .await
    .unwrap();
}
