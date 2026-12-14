use wx_core::{
    parse_transfer_xml, parse_wxpay_notification_xml, ParsedPaymentOutcome, TxKind,
    PAY_PARSER_VERSION,
};

#[test]
fn golden_wxpay_voucher_with_instant_coupon() {
    let xml = include_str!("fixtures/wxpay_voucher_with_coupon.xml");
    match parse_wxpay_notification_xml(xml) {
        ParsedPaymentOutcome::Parsed(obs) => {
            assert_eq!(obs.parser_version, PAY_PARSER_VERSION);
            assert_eq!(obs.tx_kind, TxKind::Expense);
            assert_eq!(obs.currency, "CNY");
            assert_eq!(obs.net_amount_minor, 2800);
            assert_eq!(obs.discount_minor, 500);
            assert_eq!(obs.gross_amount_minor, 3300);
            assert_eq!(obs.counterparty.as_deref(), Some("Starbucks & Co 咖啡"));
            assert_eq!(obs.pay_method.as_deref(), Some("招商银行信用卡(1234)"));
            assert_eq!(obs.item_desc.as_deref(), Some("美式咖啡大杯"));
        }
        ParsedPaymentOutcome::Unparsed(u) => panic!("unexpected DLQ: {u:?}"),
    }
}

#[test]
fn golden_wxpay_refund_des_fallback_with_unescaped_ampersand() {
    let xml = include_str!("fixtures/wxpay_refund_des_fallback_raw_amp.xml");
    match parse_wxpay_notification_xml(xml) {
        ParsedPaymentOutcome::Parsed(obs) => {
            assert_eq!(obs.tx_kind, TxKind::Refund);
            assert_eq!(obs.net_amount_minor, 1990);
            assert_eq!(obs.counterparty.as_deref(), Some("B&B 便利店"));
            assert_eq!(obs.pay_method.as_deref(), Some("零钱"));
            assert_eq!(obs.item_desc.as_deref(), Some("商品缺货退款"));
        }
        ParsedPaymentOutcome::Unparsed(u) => panic!("unexpected DLQ: {u:?}"),
    }
}

#[test]
fn golden_p2p_transfer_extracts_transfer_id_and_direction() {
    let xml = include_str!("fixtures/p2p_transfer_initiate.xml");
    match parse_transfer_xml(xml, true) {
        ParsedPaymentOutcome::Parsed(obs) => {
            assert_eq!(obs.tx_kind, TxKind::Expense);
            assert_eq!(obs.net_amount_minor, 20000);
            assert_eq!(
                obs.external_tx_id.as_deref(),
                Some("transfer:100005000120261214000001")
            );
            assert_eq!(obs.item_desc.as_deref(), Some("午饭AA"));
            assert_eq!(obs.pay_sub_type, Some(1));
        }
        ParsedPaymentOutcome::Unparsed(u) => panic!("unexpected DLQ: {u:?}"),
    }
}

#[test]
fn unknown_xml_template_routes_to_dlq_instead_of_silent_drop() {
    let xml = "<msg><appmsg><title>未知新版卡券提醒</title><des>无金额字段</des></appmsg></msg>";
    match parse_wxpay_notification_xml(xml) {
        ParsedPaymentOutcome::Unparsed(dlq) => {
            assert_eq!(dlq.parser_version, PAY_PARSER_VERSION);
            assert!(dlq.failure_reason.contains("amount"));
        }
        ParsedPaymentOutcome::Parsed(obs) => panic!("expected DLQ, got {obs:?}"),
    }
}
