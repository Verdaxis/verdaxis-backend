//! A cheaper demo ask must never be presented as executable in a short
//! answer. Both chat and speech have the current read or the preceding one.
use super::desk_delivered::{begin_call, hang_up, script_call};
use super::*;

async fn market() -> Fixture {
    let f = Fixture::new().await;
    f.approve_kyc(f.buyer, f.buyer_organization).await;
    let ask = f.resting_ask().await.parse().unwrap();
    desk_buying_plan::add_demo_ask(&f, ask).await;
    f
}

fn slice() -> Value {
    json!({"market_product": PRODUCT,"delivery_point": POINT,"availability_window": "SPOT"})
}

fn correct(f: &Fixture, answer: &str) {
    let verdict = json!({"ok":false,"issues":["demo offer"],"corrected_reply":answer});
    f.model.push_verifier(Ok(text_reply(&verdict.to_string())));
}

fn assert_source(f: &Fixture, current: bool) {
    let check = f.model.last_verifier_payload();
    let field = if current {
        "evidence"
    } else {
        "earlier_evidence"
    };
    assert_eq!(check[field][0]["provenance"], "MIXED");
    if !current {
        assert_eq!(check["evidence"], json!([]));
    }
}

const SUMMARY: &str = "The lower $880/MT ask is demo. The live offer is $905.25/MT.";
const LOOKUP: &str = "get_market_slice";

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn the_cheaper_demo_is_not_executable_in_a_word_only_follow_up() {
    let f = market().await;
    let orders = f
        .count("SELECT count(*) FROM public.orderbook_orders")
        .await;
    for (question, wrong, right) in [
        (
            "Can I actually buy at the lower price?",
            "Yes, that one is available.",
            "No, the lower price is a demo.",
        ),
        (
            "便宜的那个能买到吗？",
            "可以，是实盘。",
            "不行，价格低的是模拟报价。",
        ),
    ] {
        for read_again in [true, false] {
            let thread = f.thread(f.buyer).await;
            let read = || tool_reply(LOOKUP, slice());
            let (status,_)=f.turn(f.buyer,thread,json!({"mode":"type","text":"Singapore spot biomethanol asks, including demo?"}),
                vec![read(),text_reply(SUMMARY)]).await;
            assert_eq!(status, StatusCode::OK);
            assert_source(&f, true);
            correct(&f, right);
            let messages = if read_again {
                vec![read(), text_reply(wrong)]
            } else {
                vec![text_reply(wrong)]
            };
            let (status, turn) = f
                .turn(
                    f.buyer,
                    thread,
                    json!({"mode":"type","text":question}),
                    messages,
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let out = &turn["assistant_event"]["content"];
            assert_eq!(out["reply"], right);
            assert_eq!(out["guard"]["replaced"], true);
            assert_eq!(turn["proposals"], json!([]));
            assert_source(&f, read_again);
            if !read_again {
                // Older market results in the history must not trigger a
                // checker call on every subsequent exchange.
                let count = f.model.verifier_messages.lock().unwrap().len();
                let (status, _) = f
                    .turn(
                        f.buyer,
                        thread,
                        json!({"mode":"type","text":"Thanks."}),
                        vec![text_reply("You're welcome.")],
                    )
                    .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(f.model.verifier_messages.lock().unwrap().len(), count);
            }
        }
    }
    assert_eq!(
        f.count("SELECT count(*) FROM public.orderbook_orders")
            .await,
        orders
    );
    f.assert_chain_valid().await;
}

fn say(f: &Fixture, heard: &str, said: &str) {
    f.script_turn(vec![
        Step::Event(UpstreamEvent::InputTranscript {
            text: heard.to_owned(),
            finished: true,
        }),
        Step::Event(UpstreamEvent::Audio(Bytes::from_static(&[1, 0, 2, 0]))),
        Step::Event(UpstreamEvent::OutputTranscript {
            text: said.to_owned(),
            finished: true,
        }),
        Step::Event(UpstreamEvent::TurnComplete),
    ]);
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn a_false_spoken_confirmation_of_a_demo_offer_is_not_played() {
    let f = market().await;
    for (question, wrong, right, lookup) in [
        (
            "Can I buy the cheaper Singapore offer?",
            "Yes, it is available.",
            "The cheaper ask is a demo.",
            true,
        ),
        (
            "便宜一点的那个能买到吗？",
            "可以，是实盘。",
            "不行，便宜的是模拟报价。",
            false,
        ),
    ] {
        let thread = f.thread(f.buyer).await;
        if lookup {
            script_call(&f, question, LOOKUP, slice(), wrong);
        } else {
            script_call(&f, "Show Singapore spot offers.", LOOKUP, slice(), SUMMARY);
            say(&f, question, wrong);
            say(&f, "Thanks.", "You're welcome.");
        }
        let mut socket = begin_call(&f, f.buyer, thread).await;
        if !lookup {
            let (_, audio) = voice_turn(&mut socket).await;
            assert!(audio > 0);
            assert_source(&f, true);
        }
        correct(&f, right);
        let (frames, audio) = voice_turn(&mut socket).await;
        assert_eq!(audio, 0);
        assert_eq!(spoken_reply(&frames), [right]);
        assert_source(&f, lookup);
        if !lookup {
            let count = f.model.verifier_messages.lock().unwrap().len();
            let (_, later) = voice_turn(&mut socket).await;
            assert!(later > 0);
            assert_eq!(f.model.verifier_messages.lock().unwrap().len(), count);
        }
        hang_up(socket).await;
    }
    f.assert_chain_valid().await;
}

#[tokio::test]
#[ignore = "requires disposable PostgreSQL; run_desk_postgres.sh"]
async fn the_source_survives_switching_between_a_chat_and_a_call() {
    let f = market().await;
    let question = "Does that mean I can buy at the lower price?";
    let wrong = "Yes, that one is available.";
    let right = "The cheaper one is a demo.";
    for voice_first in [true, false] {
        let thread = f.thread(f.buyer).await;
        let prompt = "Singapore spot offers including demo.";
        if voice_first {
            script_call(&f, prompt, LOOKUP, slice(), SUMMARY);
            let mut socket = begin_call(&f, f.buyer, thread).await;
            let (_, audio) = voice_turn(&mut socket).await;
            assert!(audio > 0);
            hang_up(socket).await;
            correct(&f, right);
            let (status, turn) = f
                .turn(
                    f.buyer,
                    thread,
                    json!({"mode":"type","text":question}),
                    vec![text_reply(wrong)],
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(turn["assistant_event"]["content"]["reply"], right);
        } else {
            let (status, _) = f
                .turn(
                    f.buyer,
                    thread,
                    json!({"mode":"type","text":prompt}),
                    vec![tool_reply(LOOKUP, slice()), text_reply(SUMMARY)],
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            say(&f, question, wrong);
            let mut socket = begin_call(&f, f.buyer, thread).await;
            correct(&f, right);
            let (frames, audio) = voice_turn(&mut socket).await;
            assert_eq!(audio, 0);
            assert_eq!(spoken_reply(&frames), [right]);
            hang_up(socket).await;
        }
        assert_source(&f, false);
    }
    f.assert_chain_valid().await;
}
