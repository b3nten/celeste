use super::*;
use tokio::sync::mpsc;

// Drive the parent mailbox explicitly to test the boundary between a child
// finishing and its report being acknowledged, without scheduler timing bets.
fn supervisor(
    limit: usize,
    worker: Arc<ScriptedModel>,
) -> (Supervisor, mpsc::UnboundedReceiver<supervisor::News>) {
    let parent = Agent::builder(worker)
        .subagents([reviewer()])
        .max_subagents(limit)
        .build();
    let (news, inbox) = mpsc::unbounded_channel();
    (Supervisor::new(&parent, news), inbox)
}

fn start(supervisor: &Supervisor, task: &str) -> Result<ThreadId, String> {
    match supervisor.delegate(&spawn(task))? {
        delegation::Response::Spawned(child, _) => Ok(child),
        _ => panic!("expected spawn acknowledgement"),
    }
}

async fn receive(inbox: &mut mpsc::UnboundedReceiver<supervisor::News>) -> EventKind {
    match timeout(Duration::from_secs(3), inbox.recv())
        .await
        .unwrap()
        .unwrap()
    {
        supervisor::News::Event(event) => *event,
        supervisor::News::Question(_) => panic!("unexpected question"),
    }
}

#[tokio::test]
async fn rejects_spawns_beyond_the_limit_without_allocating_an_instance() {
    let worker = Arc::new(ScriptedModel::new(vec![Script::hanging("busy"); 2]));
    let (supervisor, _inbox) = supervisor(2, worker);
    let first = start(&supervisor, "one").unwrap();
    let second = start(&supervisor, "two").unwrap();
    assert!(
        start(&supervisor, "excess")
            .unwrap_err()
            .contains("concurrency limit")
    );
    assert_eq!(supervisor.children(), [first, second]);
    assert_eq!(supervisor.running(), [first, second]);
    supervisor.close_instance(first);
    supervisor.close_instance(second);
}

#[tokio::test]
async fn slot_is_reclaimed_on_acknowledgement_and_idle_resume_requires_capacity() {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::says("done"),
        Script::hanging("busy"),
    ]));
    let (supervisor, mut inbox) = supervisor(1, worker);
    let first = start(&supervisor, "one").unwrap();
    let report = receive(&mut inbox).await;
    assert!(matches!(report, EventKind::ChildSaid { child, .. } if child == first));
    assert!(start(&supervisor, "too early").is_err());
    supervisor.acknowledge(&report);
    let second = start(&supervisor, "two").unwrap();
    assert!(!supervisor.enqueue(first, Message::user("too early"), true));
    assert_eq!(supervisor.running(), [second]);
    assert!(supervisor.close_instance(second));
    assert!(supervisor.enqueue(first, Message::user("resume"), true));
    assert_eq!(supervisor.running(), [first]);
    supervisor.close_instance(first);
}

#[tokio::test]
async fn simultaneous_followups_compete_for_one_free_slot() {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::says("done"),
        Script::says("done"),
        Script::hanging("busy"),
    ]));
    let (supervisor, mut inbox) = supervisor(1, worker);
    let mut idle = vec![];
    for task in ["one", "two"] {
        idle.push(start(&supervisor, task).unwrap());
        let report = receive(&mut inbox).await;
        assert_eq!(
            supervisor.acknowledge(&report).unwrap().unwrap().status,
            "idle"
        );
    }
    // Use distinct OS threads: join! over synchronous enqueues can't race.
    let barrier = std::sync::Barrier::new(2);
    let resume = |id| {
        barrier.wait();
        supervisor.enqueue(id, Message::user("resume"), true)
    };
    let (a, b) = std::thread::scope(|scope| {
        let a = scope.spawn(|| resume(idle[0]));
        let b = scope.spawn(|| resume(idle[1]));
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_ne!(a, b);
    assert_eq!(supervisor.running(), [if a { idle[0] } else { idle[1] }]);
    for id in idle {
        supervisor.close_instance(id);
    }
}

#[tokio::test]
async fn queued_tasks_share_one_slot_and_close_discards_the_queue() {
    let gate = Arc::new(Gate {
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("block", "echo")]),
        Script::hanging("other"),
    ]));
    let parent = Agent::builder(worker.clone())
        .tools(gate.clone())
        .subagents([reviewer()])
        .max_subagents(2)
        .build();
    let (news, mut inbox) = mpsc::unbounded_channel();
    let supervisor = Supervisor::new(&parent, news);
    let first = start(&supervisor, "first").unwrap();
    timeout(Duration::from_secs(3), gate.entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(supervisor.enqueue(first, Message::user("queued one"), true));
    let second = start(&supervisor, "second").unwrap();
    assert!(supervisor.enqueue(first, Message::user("queued two"), true));
    assert_eq!(supervisor.instances()[0].queued, 2);
    assert_eq!(supervisor.active_ids(), [first, second]);
    assert!(supervisor.close_instance(first));
    gate.release.add_permits(1);
    let stopped = receive(&mut inbox).await;
    assert!(matches!(stopped, EventKind::ChildStopped { child, .. } if child == first));
    assert!(supervisor.acknowledge(&stopped).is_none());
    assert!(!supervisor.enqueue(first, Message::user("too late"), true));
    assert_eq!(supervisor.running(), [second]);
    let closed = supervisor
        .instances()
        .into_iter()
        .find(|s| s.id == instance::alias(first))
        .unwrap();
    assert_eq!(
        (closed.status, closed.pending, closed.queued),
        ("closed", 0, 0)
    );
    assert!(
        worker
            .requests()
            .iter()
            .all(|r| r.messages.iter().all(|m| !m.text().contains("queued")))
    );
    supervisor.close_instance(second);
}

#[tokio::test]
async fn failed_child_releases_its_slot() {
    let worker = Arc::new(ScriptedModel::new(vec![]));
    let (supervisor, mut inbox) = supervisor(1, worker);
    start(&supervisor, "fail").unwrap();
    let failure = receive(&mut inbox).await;
    assert_eq!(
        supervisor.acknowledge(&failure).unwrap().unwrap().status,
        "failed"
    );
    let next = start(&supervisor, "new work").unwrap();
    supervisor.close_instance(next);
}

#[tokio::test]
async fn raw_children_accept_text_and_structured_messages() {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::says("first"),
        Script::says("second"),
        Script::says("third"),
    ]));
    let (supervisor, mut inbox) = supervisor(1, worker.clone());
    let child = supervisor.spawn(SpawnSpec::new("initial")).unwrap();
    loop {
        if matches!(receive(&mut inbox).await, EventKind::ChildSaid { .. }) {
            break;
        }
    }
    let message = Message::user("look").with_part(Part::Attachment(Attachment::new(
        "shots/pic.png",
        "image/png",
        vec![1, 2, 3],
    )));
    assert!(supervisor.say_message(child, message.clone()));
    loop {
        if matches!(receive(&mut inbox).await, EventKind::ChildSaid { .. }) {
            break;
        }
    }
    assert!(supervisor.say(child, "plain"));
    loop {
        if matches!(receive(&mut inbox).await, EventKind::ChildSaid { .. }) {
            break;
        }
    }
    let requests = worker.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].messages[0].text(), "initial");
    assert_eq!(requests[1].messages.last().unwrap().as_ref(), &message);
    assert_eq!(requests[2].messages.last().unwrap().text(), "plain");
    supervisor.close_instance(child);
}
