use std::time::Duration;

use image::{GrayImage, Luma};
use pb_host::{manager::Manager, PocketBook, UpdateMode};
use pb_protocol::{
    parse_header, unpack, DeviceInfo, DeviceMsg, Frame, HostMsg, Update, HEADER_LEN,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

async fn message(peer: &mut TcpStream) -> HostMsg {
    let mut header = [0; HEADER_LEN];
    peer.read_exact(&mut header).await.unwrap();
    let (kind, len) = parse_header(&header).unwrap();
    let mut payload = vec![0; len];
    peer.read_exact(&mut payload).await.unwrap();
    HostMsg::decode(kind, &payload).unwrap()
}

async fn connect_agent(listener: &TcpListener) -> TcpStream {
    let (mut peer, _) = listener.accept().await.unwrap();
    assert!(matches!(message(&mut peer).await, HostMsg::GetInfo));
    let info = DeviceInfo {
        model: "test reader".into(),
        width: 3,
        height: 2,
        ..DeviceInfo::default()
    };
    peer.write_all(&DeviceMsg::Info(info).encode())
        .await
        .unwrap();
    peer
}

async fn frame(peer: &mut TcpStream) -> Frame {
    let HostMsg::Frame(frame) = message(peer).await else {
        panic!("expected display frame");
    };
    frame
}

async fn ack(peer: &mut TcpStream, id: u32) {
    peer.write_all(&DeviceMsg::Ack { id, millis: 0 }.encode())
        .await
        .unwrap();
}

#[tokio::test]
async fn waits_for_exact_ack_and_serializes_unchanged_uploads() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connecting = tokio::spawn(PocketBook::connect(listener.local_addr().unwrap()));
        let mut peer = connect_agent(&listener).await;
        let pb = connecting.await.unwrap().unwrap();
        let upload = |pb: PocketBook| async move {
            let white = GrayImage::from_pixel(3, 2, Luma([255]));
            pb.show_screen(&white, 16, UpdateMode::Partial, false).await
        };
        let mut first = tokio::spawn(upload(pb.clone()));
        let sent = frame(&mut peer).await;
        assert_eq!((sent.x, sent.y, sent.w, sent.h), (0, 0, 3, 2));
        let mut second = tokio::spawn(upload(pb.clone()));
        ack(&mut peer, sent.id + 1).await;
        assert!(timeout(Duration::from_millis(75), &mut first)
            .await
            .is_err());
        assert!(timeout(Duration::from_millis(75), &mut second)
            .await
            .is_err());
        ack(&mut peer, sent.id).await;
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
    })
    .await
    .expect("display operations timed out");
}

async fn wait_for_device(manager: &Manager) -> PocketBook {
    loop {
        if let Some(device) = manager.device() {
            return device;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn reconnect_restores_the_last_confirmed_image_before_reporting_connected() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = Manager::new(Some(listener.local_addr().unwrap().to_string()));
        let run = tokio::spawn(manager.clone().run());
        let mut first_agent = connect_agent(&listener).await;
        let device = wait_for_device(&manager).await;

        let acknowledged = GrayImage::from_pixel(3, 2, Luma([85]));
        let pending = {
            let device = device.clone();
            let image = acknowledged.clone();
            tokio::spawn(
                async move { device.show_screen(&image, 16, UpdateMode::Full, true).await },
            )
        };
        let sent = frame(&mut first_agent).await;
        ack(&mut first_agent, sent.id).await;
        pending.await.unwrap().unwrap();

        let pending = tokio::spawn(async move {
            let newer = GrayImage::from_pixel(3, 2, Luma([170]));
            device.show_screen(&newer, 16, UpdateMode::Full, true).await
        });
        frame(&mut first_agent).await;
        drop(first_agent);
        assert!(pending.await.unwrap().is_err());

        let mut second_agent = connect_agent(&listener).await;
        let restored = frame(&mut second_agent).await;
        assert_eq!(
            (restored.x, restored.y, restored.w, restored.h),
            (0, 0, 3, 2)
        );
        assert_eq!(restored.update, Update::Full);
        assert_eq!(
            unpack(restored.format, 3, 2, &restored.data),
            *acknowledged.as_raw()
        );
        assert!(manager.device().is_none());
        assert!(!manager.status().connected);
        ack(&mut second_agent, restored.id).await;
        assert_eq!(wait_for_device(&manager).await.mirror(), acknowledged);
        run.abort();
    })
    .await
    .expect("display recovery timed out");
}
