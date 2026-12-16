//! The adapter's manners, with a transport that says exactly what it is told to.

mod common;

use common::*;
use skydive_gateway::{AdapterError, Feedback, ModelAdapter, ModelOutput, TaskView};
use skydive_model_http::{AdapterConfig, HttpModel, TransportError};
use skydive_protocol::*;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn the_model_is_asked_on_the_newest_frame_once_per_turn() {
    let transport = Scripted::new([Ok(CLICK.to_owned()), Ok(DONE.to_owned())]);
    let model = HttpModel::new(
        "test-model",
        transport.clone(),
        AdapterConfig {
            max_side: 160,
            ..AdapterConfig::default()
        },
    );
    assert_eq!(model.describe().1, "test-model");
    assert!(
        !model.capabilities().supports_frame_reference,
        "a chat model cannot echo a frame id; the gateway infers the basis"
    );

    let task = task();
    model.task(&task).await.unwrap();
    // the screen is polled while the model has not looked yet
    for (id, shade) in [(1, 0), (2, 10), (3, 20)] {
        model.frame(&frame(id, shade)).await.unwrap();
    }
    let ModelOutput::Proposal(proposal) = says(&model).await.unwrap() else {
        panic!("the model's answer is a proposal")
    };
    assert_eq!(transport.asked(), 1, "three frames, one look");
    assert_eq!(
        proposal.basis,
        ProposalBasis::Unspecified,
        "a chat model cannot reference frames; the gateway infers the basis"
    );
    assert_eq!(proposal.planner_id, "test-model");
    assert_eq!(proposal.proposal_id, "http-1");
    assert!(
        proposal.model_risk_hint.is_none(),
        "risk is not the model's to claim"
    );
    let (text, jpeg) = shown(&transport.request(0));
    assert!(text.starts_with("TASK: switch the lamp on\n\nWHAT HAPPENED SO FAR:\nNothing yet."));
    assert!(text.contains("SCREENSHOT: 160x100 pixels."));
    assert_eq!(
        &jpeg[..3],
        &[0xFF, 0xD8, 0xFF],
        "a JPEG, scaled to the long side allowed"
    );
    assert!(
        matches!(proposal.kind, ProposedKind::Click { .. }),
        "{:?}",
        proposal.kind
    );

    // frames keep coming while the proposal is with the core: nothing is asked
    model.frame(&frame(4, 30)).await.unwrap();
    asks_nothing(&model).await;
    let action_id = ActionId::new();
    model
        .feedback(&Feedback::ProposalAccepted {
            proposal_id: "http-1".to_owned(),
            action_id,
        })
        .await
        .unwrap();
    asks_nothing(&model).await;
    assert_eq!(transport.asked(), 1);

    // the core is done with it: the next look is at a frame from after that
    model
        .feedback(&Feedback::ActionState {
            action_id,
            from: ActionState::Ready,
            to: ActionState::Succeeded,
        })
        .await
        .unwrap();
    asks_nothing(&model).await;
    assert_eq!(
        transport.asked(),
        1,
        "frame 4 shows the screen from before the action ended"
    );
    model.frame(&frame(5, 200)).await.unwrap();
    let ModelOutput::Proposal(second) = says(&model).await.unwrap() else {
        panic!("the model's answer is a proposal")
    };
    assert_eq!(second.basis, ProposalBasis::Unspecified);
    assert_eq!(second.proposal_id, "http-2");
    assert_eq!(transport.asked(), 2);
    let (text, _) = shown(&transport.request(1));
    assert!(
        text.contains(
            "\nYou click left at (250, 400): accepted.\nYou click left at (250, 400): succeeded."
        ),
        "the model is told what became of its suggestion: {text}"
    );
    assert!(!text.contains("Nothing yet"));

    // The second answer says the task is done. The core puts that to the user,
    // and while they think, the model is not asked, however many frames come.
    let action_id = ActionId::new();
    model
        .feedback(&Feedback::ProposalAccepted {
            proposal_id: "http-2".to_owned(),
            action_id,
        })
        .await
        .unwrap();
    model
        .feedback(&Feedback::ActionState {
            action_id,
            from: ActionState::Validated,
            to: ActionState::AwaitingApproval,
        })
        .await
        .unwrap();
    model.frame(&frame(6, 0)).await.unwrap();
    asks_nothing(&model).await;
    assert_eq!(transport.asked(), 2);

    // the user does not agree: the model is asked again, and told so
    model
        .feedback(&Feedback::Decision {
            action_id,
            allow: false,
        })
        .await
        .unwrap();
    model
        .feedback(&Feedback::ActionState {
            action_id,
            from: ActionState::AwaitingApproval,
            to: ActionState::Rejected,
        })
        .await
        .unwrap();
    model.frame(&frame(7, 0)).await.unwrap();
    transport
        .answers
        .lock()
        .unwrap()
        .push_back(Ok(CLICK.to_owned()));
    let ModelOutput::Proposal(third) = says(&model).await.unwrap() else {
        panic!("the model's answer is a proposal")
    };
    assert_eq!(third.basis, ProposalBasis::Unspecified);
    assert_eq!(transport.asked(), 3);
    let (text, _) = shown(&transport.request(2));
    assert!(
        text.contains(
            "You say the task is done: the user does not agree that the task is done. Look at the screen again and keep going."
        ),
        "{text}"
    );
}

#[tokio::test]
async fn a_new_task_starts_with_a_clean_history_and_a_fresh_look() {
    let transport = Scripted::new([Ok(CLICK.to_owned()), Ok(DONE.to_owned())]);
    let model = HttpModel::new("m", transport.clone(), AdapterConfig::default());
    let first = task();
    model.task(&first).await.unwrap();
    model.frame(&frame(1, 0)).await.unwrap();
    says(&model).await.unwrap();
    let action_id = ActionId::new();
    model
        .feedback(&Feedback::ProposalAccepted {
            proposal_id: "http-1".to_owned(),
            action_id,
        })
        .await
        .unwrap();
    model
        .feedback(&Feedback::ActionState {
            action_id,
            from: ActionState::Ready,
            to: ActionState::Succeeded,
        })
        .await
        .unwrap();

    // the same task continues after an interruption: what happened before is still true
    model.task(&first).await.unwrap();
    model.frame(&frame(2, 0)).await.unwrap();
    says(&model).await.unwrap();
    assert!(shown(&transport.request(1)).0.contains("succeeded"));
    model
        .feedback(&Feedback::TaskState {
            state: TaskState::Completed,
        })
        .await
        .unwrap();
    asks_nothing(&model).await;

    // another task: nothing of the one before is carried over
    let second = TaskView {
        user_intent: "type hello".to_owned(),
        ..task()
    };
    model.task(&second).await.unwrap();
    asks_nothing(&model).await;
    model.frame(&frame(3, 0)).await.unwrap();
    transport
        .answers
        .lock()
        .unwrap()
        .push_back(Ok(CLICK.to_owned()));
    says(&model).await.unwrap();
    let (text, _) = shown(&transport.request(2));
    assert!(
        text.starts_with("TASK: type hello\n\nWHAT HAPPENED SO FAR:\nNothing yet."),
        "{text}"
    );
}

#[tokio::test]
async fn a_bad_answer_costs_time_and_a_little_patience() {
    let refused = || TransportError::Status {
        status: 500,
        body: "busy".to_owned(),
    };
    let transport = Scripted::new([
        Err(refused()),
        Ok("I cannot help with that.".to_owned()),
        Ok(CLICK.to_owned()),
    ]);
    let model = HttpModel::new(
        "m",
        transport.clone(),
        AdapterConfig {
            retry_after_bad_answer: Duration::from_millis(80),
            patience: 3,
            ..AdapterConfig::default()
        },
    );
    model.task(&task()).await.unwrap();
    model.frame(&frame(1, 0)).await.unwrap();
    // asked at once, because someone is waiting on what it says; the endpoint refuses
    asks_nothing(&model).await;
    assert_eq!(transport.asked(), 1);
    // not asked again before the time is up
    tokio::time::sleep(Duration::from_millis(40)).await;
    asks_nothing(&model).await;
    assert_eq!(transport.asked(), 1);

    tokio::time::sleep(Duration::from_millis(80)).await;
    asks_nothing(&model).await;
    assert_eq!(
        transport.asked(),
        1,
        "nor without a frame nobody has looked at"
    );

    model.frame(&frame(2, 0)).await.unwrap();
    // asked again: this time the answer is not one action
    asks_nothing(&model).await;
    assert_eq!(transport.asked(), 2);

    tokio::time::sleep(Duration::from_millis(120)).await;
    model.frame(&frame(3, 0)).await.unwrap();
    let ModelOutput::Proposal(proposal) = says(&model).await.unwrap() else {
        panic!("the third answer is a proposal")
    };
    assert_eq!(
        proposal.basis,
        ProposalBasis::Unspecified,
        "the third answer's basis is inferred too"
    );
    assert_eq!(transport.asked(), 3);
}

#[tokio::test]
async fn a_model_that_keeps_answering_badly_is_called_unreachable() {
    let transport = Scripted::new([
        Ok("I cannot help with that.".to_owned()),
        Err(TransportError::Timeout),
    ]);
    let model = HttpModel::new(
        "m",
        transport,
        AdapterConfig {
            retry_after_bad_answer: Duration::from_millis(10),
            patience: 2,
            ..AdapterConfig::default()
        },
    );
    model.task(&task()).await.unwrap();
    model.frame(&frame(1, 0)).await.unwrap();
    let model_speaking = model.clone();
    let speaking = tokio::spawn(async move { model_speaking.next_output().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    model.frame(&frame(2, 0)).await.unwrap();
    let error = speaking.await.unwrap().unwrap_err();
    assert!(
        matches!(&error, AdapterError::Unreachable(reason) if reason.contains("2 answers in a row") && reason.contains("did not answer in time")),
        "{error}"
    );
}

#[tokio::test]
async fn an_answer_to_a_task_that_ended_meanwhile_is_not_given() {
    let release = Arc::new(tokio::sync::Notify::new());
    let transport = Arc::new(Released {
        release: release.clone(),
        answer: CLICK.to_owned(),
    });
    let model = HttpModel::new("m", transport, AdapterConfig::default());
    let model_speaking = model.clone();
    model.task(&task()).await.unwrap();
    model.frame(&frame(1, 0)).await.unwrap();
    let mut speaking = tokio::spawn(async move { model_speaking.next_output().await });
    tokio::time::sleep(Duration::from_millis(20)).await;

    // while the model thinks, the task is taken away from it
    model
        .feedback(&Feedback::TaskState {
            state: TaskState::Cancelled,
        })
        .await
        .unwrap();
    release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut speaking)
            .await
            .is_err(),
        "the answer to a task that ended is dropped, and the model waits"
    );
    speaking.abort();
    release.notify_one();

    // a new task, a new look, and the answer that comes then is given
    model.task(&task()).await.unwrap();
    model.frame(&frame(2, 0)).await.unwrap();
    let ModelOutput::Proposal(proposal) = says(&model).await.unwrap() else {
        panic!("the model's answer is a proposal")
    };
    assert_eq!(proposal.basis, ProposalBasis::Unspecified);
}

#[tokio::test]
async fn a_user_who_agrees_that_the_task_is_done_ends_the_asking() {
    let transport = Scripted::new([Ok(DONE.to_owned())]);
    let model = HttpModel::new("m", transport.clone(), AdapterConfig::default());
    model.task(&task()).await.unwrap();
    model.frame(&frame(1, 0)).await.unwrap();
    says(&model).await.unwrap();
    let action_id = ActionId::new();
    let answers = [
        Feedback::ProposalAccepted {
            proposal_id: "http-1".to_owned(),
            action_id,
        },
        Feedback::Decision {
            action_id,
            allow: true,
        },
        Feedback::ActionState {
            action_id,
            from: ActionState::AwaitingApproval,
            to: ActionState::Succeeded,
        },
        Feedback::TaskState {
            state: TaskState::Completed,
        },
    ];
    for answer in &answers {
        model.feedback(answer).await.unwrap();
    }
    model.frame(&frame(2, 0)).await.unwrap();
    asks_nothing(&model).await;
    assert_eq!(
        transport.asked(),
        1,
        "the task is over: there is nothing left to ask"
    );
}

#[tokio::test]
async fn a_refused_action_and_an_unanswered_one_are_told_apart() {
    let transport = Scripted::new([Ok(TYPE.to_owned()), Ok(TYPE.to_owned())]);
    let model = HttpModel::new("m", transport.clone(), AdapterConfig::default());
    model.task(&task()).await.unwrap();
    model.frame(&frame(1, 0)).await.unwrap();
    says(&model).await.unwrap();
    let first = ActionId::new();
    for answer in [
        Feedback::ProposalAccepted {
            proposal_id: "http-1".to_owned(),
            action_id: first,
        },
        Feedback::Decision {
            action_id: first,
            allow: false,
        },
        Feedback::ActionState {
            action_id: first,
            from: ActionState::AwaitingApproval,
            to: ActionState::Rejected,
        },
    ] {
        model.feedback(&answer).await.unwrap();
    }
    model.frame(&frame(2, 0)).await.unwrap();
    says(&model).await.unwrap();
    let second = ActionId::new();
    for answer in [
        Feedback::ProposalAccepted {
            proposal_id: "http-2".to_owned(),
            action_id: second,
        },
        Feedback::Decision {
            action_id: second,
            allow: false,
        },
        Feedback::ActionState {
            action_id: second,
            from: ActionState::AwaitingApproval,
            to: ActionState::Expired,
        },
    ] {
        model.feedback(&answer).await.unwrap();
    }
    model.frame(&frame(3, 0)).await.unwrap();
    transport
        .answers
        .lock()
        .unwrap()
        .push_back(Ok(TYPE.to_owned()));
    says(&model).await.unwrap();
    let (text, _) = shown(&transport.request(2));
    assert!(
        text.contains("You type \"hello\": the user refused."),
        "{text}"
    );
    assert!(
        text.contains("You type \"hello\": nobody answered in time, so it was not approved."),
        "{text}"
    );
}
