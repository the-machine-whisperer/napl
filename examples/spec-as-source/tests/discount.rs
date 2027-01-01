use pricing_sample::pricing::discount;

#[test]
fn takes_the_percentage_off() {
    assert_eq!(discount(200, 10), 180);
}
