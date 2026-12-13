// SPDX-FileCopyrightText: 2024-2026 P2Poolv2 Developers (see AUTHORS)
//
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The operator name of this node's coinbase tag when `pool_signature`
//! names none (`docs/stratum.md`, "The coinbase tag").
//!
//! The operator line names the pool an explorer attributes a block to. The
//! config sets it with `pool_signature`, but unset, blank or the old default
//! `P2Poolv2` named no operator, so the line was `Unknown` and every such
//! pool looked the same. This module makes a name the first time one is
//! needed and keeps it in a file beside the store
//! (`NetworkConfig::operator_name_file`), so the tag carries the same
//! operator across restarts. A `pool_signature` that names an operator wins
//! and the file is left alone; removing it later brings the generated name
//! back.
//!
//! A name is two words joined, `GoldenHarbor`, picked from word lists of
//! five hundred words each by a seed hashed from this node's key file. The
//! lists hold ASCII letters and short words only, so a generated name
//! passes the coinbase name rules within [`MIN_OPERATOR_ROOM`] by
//! construction: it is never cut and never left out of the tag. What lands
//! in the file is checked again on every start, and a file that does not
//! hold a usable name holds a new one.

use crate::config::coinbase_tag::{
    COINBASE_TAG_MARKER, MIN_OPERATOR_ROOM, UNKNOWN_OPERATOR, check_coinbase_name,
};
use bitcoin::hashes::{Hash, sha256};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// The longest word of either list, chosen so two words joined stay within
/// [`MIN_OPERATOR_ROOM`] and no word nears the address guard's length.
const MAX_WORD_LENGTH: usize = 10;

/// Two words of at most [`MAX_WORD_LENGTH`] characters fit the guaranteed
/// operator room without ever being cut.
const _: () = assert!(2 * MAX_WORD_LENGTH <= MIN_OPERATOR_ROOM);

/// The number of words each list holds, so the name space a seed picks
/// from is the size the collision odds are figured from.
const WORD_LIST_LENGTH: usize = 500;

/// The words the first half of a generated name is taken from.
const ADJECTIVES: &str = "Able Acute Adroit Agile Alert Ample Ancient Angled Antic \
    Apt Arctic Ardent Argent Arid Artful Ashen Ashy Astral Astute Atomic Audacious \
    Austere Avid Azure Bald Balmy Beloved Black Blank Blazing Blithe Blond Blue \
    Blunt Blustery Bold Bonny Booming Boundless Brave Brawny Breezy Bright \
    Brilliant Brisk Broad Bronze Bubbly Bucolic Buoyant Burly Burnished Bustling \
    Calm Candid Capable Cerulean Chalky Charming Chaste Chilled Chilly Chirpy \
    Chivalrous Civil Classy Clean Clear Clever Cloudless Cloudy Coastal Coherent \
    Comely Compact Composed Concise Confident Cool Cordial Courteous Cozy Craggy \
    Crisp Crooked Cryptic Curious Curved Dainty Damp Dapper Daring Dauntless \
    Dazzling Debonair Deep Deft Delicate Dense Devout Dewy Dignified Diligent \
    Dimpled Discreet Distant Docile Dour Downy Droll Dry Dusky Dynamic Eager \
    Earnest Earthy East Easy Ebony Ebullient Elastic Elated Elegant Elfin Elite \
    Eloquent Emerald Enchanted Endless Engaging Enticing Equal Eternal Ethereal \
    Ethical Even Evergreen Exacting Exemplary Exquisite Fabled Faded Fair Faithful \
    Fallow Fancy Fastidious Fawn Fearless Felicitous Feline Fervent Fervid Festive \
    Fierce Fiery Fine Firm Flawless Fleecy Fleet Flexible Flowery Fluent Foamy \
    Foggy Folksy Fond Foolish Formal Fortunate Fresh Friendly Frigid Frisky Frosty \
    Fruitful Full Funny Fuzzy Gallant Genial Gentle Gifted Gilded Giving Glacial \
    Glad Glassy Gleaming Gleeful Glossy Glowing Golden Graceful Gracious Grand \
    Grassy Grateful Great Green Gregarious Grizzled Groovy Guileless Halcyon Happy \
    Hard Hardy Harmonious Hazy Healthy Hearty Heavenly Heavy Hefty Heroic Hollow \
    Homespun Honest Honeyed Hopeful Hospitable Humble Humorous Hurried Hushed Husky \
    Icy Ideal Idle Idyllic Impish Imposing Incisive Inland Inner Innocent Intense \
    Inventive Inviting Jagged Jaunty Jolly Jovial Joyful Judicious Juicy Jumpy Just \
    Keen Kind Kinetic Knightly Knotty Lanky Large Light Limber Linear Lively Lofty \
    Long Loose Loquacious Loving Loyal Lucid Lucky Luminous Lush Lustrous Lyrical \
    Magical Majestic Meek Mellow Melodic Merry Mighty Mild Minty Mirthful Misty \
    Modern Modest Motley Mottled Muscular Musical Myriad Native Natural Neat New \
    Nifty Nimble Noble Normal Northern Nutty Oaken Observant Oceanic Old Open \
    Optimistic Orderly Ordinary Organic Ornate Palatial Pale Palpable Pastel Pearly \
    Pensive Peppy Perky Pink Placid Playful Pleasant Plucky Poised Polished Polite \
    Powdery Precise Pretty Prim Pristine Proud Prudent Punctual Purplish Quaint \
    Quick Quiet Quirky Radiant Rapid Ready Receptive Redolent Reflective Regal \
    Relaxed Reliable Renowned Resolute Reticent Reverent Rich Rigid Ripe Risky \
    Robust Rosy Round Royal Ruddy Rustic Safe Saintly Salient Salty Sane Sassy \
    Savvy Scrupulous Sedate Sensible Serene Shallow Sharp Shiny Silent Silken \
    Silver Simple Sincere Skilled Sleek Slow Small Smooth Snappy Snowy Sociable \
    Soft Solemn Solid Solitary Somber Sonorous Soothing Spacious Sparkling Spicy \
    Sprightly Spry Stable Stalwart Stately Staunch Steadfast Steady Stellar \
    Sterling Stoic Stout Strapping Strong Studious Sturdy Suave Sublime Sunny \
    Superb Sweet Swift Taciturn Tactful Talented Tame Tawny Tenacious Tender Thick \
    Thin Thorough Thoughtful Thrifty Thriving Tidy Timid Tiny Tireless Tolerant \
    Tousled Towering Tranquil Tremendous Trim Triumphant Tropical True Ultra \
    Unassuming Unbroken Unerring Uniform Unique Unruffled Unsmiling Upbeat Upright \
    Urban Urbane Valiant Vast Velvet Verdant Vernal Versatile Vibrant Vigilant \
    Vigorous Virtuous Vital Vivid Volcanic Voracious Warm Watchful Wavy Wealthy \
    Weathered Western Whimsical White Whole Wide Wild Wily Windy Wintry Wistful \
    Witty Wondrous Worthy Wry Yellow Yielding Young Youthful Zany Zealous Zesty";

/// The words the second half of a generated name is taken from.
const NOUNS: &str = "Acorn Agate Alder Almond Aloe Alpaca Amethyst Amulet Anchor \
    Antelope Anvil Apple Apricot Arrow Aspen Aster Atoll Aurora Badger Ballad Banjo \
    Barley Basin Basket Bat Bay Beach Bear Beaver Beech Beetle Bell Bellows Bench \
    Berry Birch Bison Bliss Bluff Boar Boat Bounty Bracelet Bramble Breeze Brook \
    Broom Cabin Candle Canyon Caribou Carpet Cascade Castle Cat Cave Cello Chain \
    Channel Charm Cheer Cheetah Chest Chestnut Church Cider Citrus Clarinet Cliff \
    Clock Cloud Clover Coast Cobalt Coconut Comet Copper Corn Corona Cottage Cove \
    Cow Coyote Crab Cradle Cranberry Crane Crate Creek Crescent Crocodile Crocus \
    Crown Cucumber Curlew Cypress Daffodil Daisy Dance Dandelion Dawn Deer Delight \
    Delta Diamond Dingo Dog Dogwood Dolphin Dome Donkey Dove Dragonfly Dream \
    Drizzle Drum Duck Dugong Dune Echo Eclipse Eel Egret Elder Elephant Elk Elm \
    Estuary Falcon Farm Feather Fennel Fern Ferret Fiddle Fife Fig Fir Fjord Flute \
    Fog Forge Fortress Fortune Fox Foxglove Frog Frost Furnace Gala Galaxy Garnet \
    Gazelle Gem Geyser Gibbon Ginger Glee Glow Goat Goblet Gold Gondola Gorge \
    Gorilla Gourd Grace Grain Granite Grape Hail Hall Hammer Harbor Hare Harmony \
    Harp Haven Hazel Hearth Heather Helmet Heron Hibiscus Hickory Hill Holly Honey \
    Hope Horse Hound Humor Hut Hyena Ibex Ibis Inlet Inn Iris Iron Island Isle Ivy \
    Jackal Jaguar Jasmine Javelin Jet Jewel Jubilee Juniper Kangaroo Kelp Kestrel \
    Kettle Kite Kitten Koala Ladder Lagoon Lake Lamp Lantern Lapwing Larch Lark \
    Laurel Lavender Lead Lemon Lentil Leopard Lily Linden Lion Llama Locust Lodge \
    Loom Loon Lotus Lullaby Lute Macaw Magnolia Malt Mandarin Maple Marble Marigold \
    Marsh Meadow Meadowlark Melody Mercury Merlin Mesa Meteor Mill Mirror Mirth \
    Mist Mole Monkey Moose Mosaic Moss Mountain Mouse Mulberry Mule Muse Mushroom \
    Narwhal Nebula Nectar Nettle Newt Nickel Noodle Nova Nuthatch Nutmeg Oar Oasis \
    Oboe Obsidian Octopus Ode Olive Onyx Orangutan Orbit Orchid Organ Osprey Otter \
    Owl Ox Paddle Palace Palm Panda Pansy Panther Parakeet Parrot Parsley Partridge \
    Pavilion Peach Peacock Peanut Pear Pearl Pecan Pelican Penguin Peninsula Peony \
    Pepper Petunia Pheasant Piano Pickle Pig Pigeon Pine Pineapple Pipe Planet \
    Platinum Platypus Plover Plum Poem Pontoon Pony Poplar Poppy Porcupine Porpoise \
    Possum Prairie Prelude Primrose Puffin Pumpkin Quail Quartz Quasar Quill Quince \
    Rabbit Raft Rail Rainbow Raisin Ram Rat Reef Reindeer Rice Ridge River Robin \
    Rock Romance Rook Rosemary Rowan Ruby Rudder Saddle Saffron Sage Salt Sand \
    Sandpiper Sapphire School Sconce Scroll Scythe Serenade Shackle Shed Sheep \
    Shingle Shore Shrew Shrike Shrine Skunk Sleet Sloth Slug Snake Snapdragon Snipe \
    Snow Sonata Spade Sparrow Spider Spinach Spirit Spoon Spoonbill Sprig Spring \
    Spruce Squash Squirrel Staff Stag Starling Steel Steeple Stoat Stork Storm \
    Story Stove Sturgeon Summit Sunflower Swallow Swamp Swan Sycamore Tale \
    Tambourine Tassel Teak Temple Tempo Tern Terrace Thimble Thistle Thornbill \
    Thunder Thyme Tide Tiger Timpani Toad Topaz Torch Tortoise Toucan Tower Trestle \
    Trombone Trowel Trumpet Tuba Tuber Tulip Turkey Turquoise Turret Turtle Twine \
    Umbra Umbrella Valley Vapor Verse Vessel Villa Viola Violet Violin Vireo \
    Vulture Wagon Walnut Waltz Warbler Wheat Wicket Wigeon Willow Wind Windmill \
    Wish Wisteria Wombat Woodcock Wren Yak Yew Yogurt Yoke Zebra Zenith Zephyr \
    Zodiac";

/// Every word holds ASCII letters only, so a generated name breaks no
/// character rule, and none is longer than [`MAX_WORD_LENGTH`].
const _: () = assert!(words_are_letters(ADJECTIVES) && words_are_letters(NOUNS));

/// Each list holds [`WORD_LIST_LENGTH`] words, so the name space a seed
/// picks from is the size the collision odds are counted over.
const _: () =
    assert!(word_count(ADJECTIVES) == WORD_LIST_LENGTH && word_count(NOUNS) == WORD_LIST_LENGTH);

/// Each list is alphabetical, which also means no word appears twice in
/// that list, so each index of a list names a different word.
const _: () = assert!(words_are_alphabetical(ADJECTIVES) && words_are_alphabetical(NOUNS));

/// The two lists hold no word in common, so a generated name never joins
/// a word to itself.
const _: () = assert!(words_are_disjoint(ADJECTIVES, NOUNS));

/// Whether every word of `words` (separated by single spaces) holds ASCII
/// letters only and at most [`MAX_WORD_LENGTH`] of them.
const fn words_are_letters(words: &str) -> bool {
    let bytes = words.as_bytes();
    let mut word_length = 0;
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b' ' {
            if word_length == 0 || word_length > MAX_WORD_LENGTH {
                return false;
            }
            word_length = 0;
        } else if !byte.is_ascii_alphabetic() {
            return false;
        } else {
            word_length += 1;
        }
        index += 1;
    }
    word_length > 0 && word_length <= MAX_WORD_LENGTH
}

/// The number of words in `words`, separated by single spaces.
const fn word_count(words: &str) -> usize {
    let bytes = words.as_bytes();
    let mut count = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b' ' {
            count += 1;
        }
        index += 1;
    }
    count + 1
}

/// How two byte ranges of words sort: negative when the first is the
/// smaller word, zero when both hold the same letters, positive otherwise.
const fn compare_words(
    first: &[u8],
    first_range: (usize, usize),
    second: &[u8],
    second_range: (usize, usize),
) -> i32 {
    let first_length = first_range.1 - first_range.0;
    let second_length = second_range.1 - second_range.0;
    let mut offset = 0;
    while offset < first_length && offset < second_length {
        let first_byte = first[first_range.0 + offset];
        let second_byte = second[second_range.0 + offset];
        if first_byte != second_byte {
            return first_byte as i32 - second_byte as i32;
        }
        offset += 1;
    }
    first_length as i32 - second_length as i32
}

/// Whether every word of `words` sorts strictly after the one before it,
/// one pass over the list: no word appears twice when it does, which is
/// how a list of this size is kept duplicate-free at compile time.
const fn words_are_alphabetical(words: &str) -> bool {
    let bytes = words.as_bytes();
    let mut previous: Option<(usize, usize)> = None;
    let mut word_start = 0;
    let mut position = 0;
    while position <= bytes.len() {
        if position == bytes.len() || bytes[position] == b' ' {
            let word_range = (word_start, position);
            if let Some(previous_range) = previous
                && compare_words(bytes, previous_range, bytes, word_range) >= 0
            {
                return false;
            }
            previous = Some(word_range);
            word_start = position + 1;
        }
        position += 1;
    }
    true
}

/// Whether two lists, each sorted, hold no word in common: a merge steps
/// through both at once and finds the same word on both sides never.
const fn words_are_disjoint(first: &str, second: &str) -> bool {
    let (first_bytes, second_bytes) = (first.as_bytes(), second.as_bytes());
    let mut first_position = 0;
    let mut second_position = 0;
    while first_position < first_bytes.len() && second_position < second_bytes.len() {
        let mut first_end = first_position;
        while first_end < first_bytes.len() && first_bytes[first_end] != b' ' {
            first_end += 1;
        }
        let mut second_end = second_position;
        while second_end < second_bytes.len() && second_bytes[second_end] != b' ' {
            second_end += 1;
        }
        let order = compare_words(
            first_bytes,
            (first_position, first_end),
            second_bytes,
            (second_position, second_end),
        );
        if order == 0 {
            return false;
        }
        if order < 0 {
            first_position = first_end + 1;
        } else {
            second_position = second_end + 1;
        }
    }
    true
}

/// The operator line this node writes: `configured` when it names an
/// operator, else the name held in `name_file`, made there on the first
/// start that needs one.
///
/// `seed_source` is this node's key file, the seed of a first name; it is
/// read only when a name is made, never again.
pub fn resolve_operator_name(
    configured: Option<&str>,
    name_file: &Path,
    seed_source: Option<&Path>,
) -> String {
    if let Some(configured) = configured
        && names_an_operator(configured)
    {
        return configured.to_string();
    }
    load_or_create(name_file, seed_source)
}

/// What `pool_signature` says counts as an operator, the same reading
/// `operator_line` makes: not unset, not blank and not `P2Poolv2`, the old
/// default, each of which named no operator.
fn names_an_operator(configured: &str) -> bool {
    let trimmed = configured
        .trim_matches(|character: char| character == '/' || character.is_ascii_whitespace());
    !trimmed.is_empty() && trimmed != COINBASE_TAG_MARKER
}

/// The name in `name_file`, or a new one written there: a file that does
/// not exist yet or does not hold a usable name gives a name made from the
/// seed, and a name that cannot be made usable degrades to
/// [`UNKNOWN_OPERATOR`], what this node wrote before it generated names,
/// with the reason logged.
fn load_or_create(name_file: &Path, seed_source: Option<&Path>) -> String {
    match fs::read_to_string(name_file) {
        Ok(contents) => {
            let held = contents.trim().to_string();
            match unusable_reason(&held) {
                Some(reason) => warn!(
                    "The operator name in {} is unusable ({reason}); a new one is written there",
                    name_file.display()
                ),
                None => return held,
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warn!(
            "Cannot read the operator name in {}: {error}; a new one is written there",
            name_file.display()
        ),
    }
    let generated = generate(&seed(seed_source));
    match unusable_reason(&generated) {
        Some(reason) => {
            warn!(
                "The generated operator name {generated:?} is unusable ({reason}); the operator line is {UNKNOWN_OPERATOR}"
            );
            UNKNOWN_OPERATOR.to_string()
        }
        None => {
            write_name(name_file, &generated);
            info!(
                "The operator line of the coinbase tag is {generated:?}, generated on the first start and kept in {}",
                name_file.display()
            );
            generated
        }
    }
}

/// Why `name` cannot go on the operator line, `None` when it can: the
/// coinbase name rules within [`MIN_OPERATOR_ROOM`], and never a name the
/// tag rules read as no operator.
fn unusable_reason(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("it is empty".to_string());
    }
    if name == UNKNOWN_OPERATOR || name == COINBASE_TAG_MARKER {
        return Some("the tag writes it for a pool with no operator".to_string());
    }
    check_coinbase_name(name, MIN_OPERATOR_ROOM).err()
}

/// Two words joined, `GoldenHarbor`, picked from the word lists by `seed`.
fn generate(seed: &[u8; 32]) -> String {
    let adjective = word_at(ADJECTIVES, pick(seed, 0));
    let noun = word_at(NOUNS, pick(seed, 2));
    format!("{adjective}{noun}")
}

/// The word `index` counts to in `words` (separated by single spaces),
/// wrapping around the end of the list.
fn word_at(words: &str, index: usize) -> &str {
    let count = word_count(words);
    words.split(' ').nth(index % count).unwrap_or_default()
}

/// The index a pair of seed bytes picks with: every name the same seed
/// gives is the same name, so a restart that reads no file still lands on
/// the name the file holds.
fn pick(seed: &[u8; 32], at: usize) -> usize {
    usize::from(u16::from_le_bytes([seed[at], seed[at + 1]]))
}

/// What a first name is made from: this node's key file when it can be
/// read, else the time, which is enough because the name is written down
/// and the seed is never needed again.
fn seed(seed_source: Option<&Path>) -> [u8; 32] {
    let material: Vec<u8> = match seed_source.and_then(|path| fs::read(path).ok()) {
        Some(key_bytes) => key_bytes,
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|since| since.as_nanos().to_le_bytes().to_vec())
            .unwrap_or_default(),
    };
    sha256::Hash::hash(&material).to_byte_array()
}

/// Keep `name` at `name_file`, making the directory beside the store when
/// it is missing. A failure here is a warning, never a stop: the name this
/// start uses is in memory either way, and the next start makes one again.
fn write_name(name_file: &Path, name: &str) {
    if let Some(parent) = name_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        && let Err(error) = fs::create_dir_all(parent)
    {
        warn!(
            "Cannot create {} for the operator name: {error}",
            parent.display()
        );
        return;
    }
    if let Err(error) = fs::write(name_file, name) {
        warn!(
            "Cannot keep the operator name in {}: {error}; a later start makes another one",
            name_file.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StratumConfig;
    use crate::stratum::work::coinbase_tag::coinbase_tag_for_node;
    use crate::test_utils::test_share_chain_id;
    use bitcoindrpc::BitcoinRpcConfig;
    use tempfile::tempdir;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The word lists are held at the size the collision odds are counted
    /// over, spelled out here rather than only through
    /// [`WORD_LIST_LENGTH`]: a list that shrinks together with the constant
    /// it is checked against still fails here.
    #[test]
    fn the_word_lists_hold_five_hundred_words_each() {
        assert_eq!(word_count(ADJECTIVES), 500, "the adjective list");
        assert_eq!(word_count(NOUNS), 500, "the noun list");
    }

    /// A name the first start needs is written down and read back, so the
    /// tag carries the same operator after a restart.
    #[test]
    fn a_generated_operator_name_survives_a_restart() {
        let dir = tempdir().unwrap();
        let name_file = dir.path().join("operator_name");

        let first = resolve_operator_name(None, &name_file, None);

        assert!(name_file.exists(), "the name is written on the first start");
        let second = resolve_operator_name(None, &name_file, None);
        assert_eq!(first, second, "the same name is read on the next start");
    }

    /// A configured `pool_signature` is written as it is, and the file of
    /// generated names is left alone: removing the setting later brings the
    /// generated name back.
    #[test]
    fn a_configured_signature_wins_and_the_generated_name_is_kept() {
        let dir = tempdir().unwrap();
        let name_file = dir.path().join("operator_name");
        let generated = resolve_operator_name(None, &name_file, None);

        let configured = resolve_operator_name(Some("CyberAshven"), &name_file, None);

        assert_eq!(configured, "CyberAshven");
        let after = resolve_operator_name(None, &name_file, None);
        assert_eq!(after, generated, "the generated name comes back");
    }

    /// The old defaults of `pool_signature` named no operator: each gives a
    /// generated name, never `Unknown` and never `P2Poolv2`.
    #[test]
    fn blank_and_legacy_signatures_generate_a_name() {
        let dir = tempdir().unwrap();
        let blank = resolve_operator_name(Some("   "), &dir.path().join("blank_name"), None);
        let legacy = resolve_operator_name(Some("P2Poolv2"), &dir.path().join("legacy_name"), None);

        assert_ne!(blank, UNKNOWN_OPERATOR);
        assert_ne!(blank, COINBASE_TAG_MARKER);
        assert_ne!(legacy, UNKNOWN_OPERATOR);
        assert_ne!(legacy, COINBASE_TAG_MARKER);
    }

    /// Whatever the seed, a generated name holds only letters, fits the
    /// guaranteed operator room and is a name the tag keeps, so the line is
    /// never cut and never left out.
    #[test]
    fn a_generated_name_passes_the_coinbase_name_rules() {
        let zero = generate(&[0u8; 32]);
        let full = generate(&[0xffu8; 32]);
        let mixed = generate(&[
            0x1f, 0xe7, 0x42, 0x9c, 0x03, 0xa1, 0x77, 0x5b, 0xc4, 0x18, 0x6d, 0xf0, 0x22, 0x8a,
            0x35, 0xbe, 0x91, 0x06, 0x4e, 0xd8, 0x7a, 0x11, 0x59, 0xaa, 0x68, 0x3f, 0x0c, 0xb2,
            0x27, 0x64, 0xe9, 0x15,
        ]);

        assert_eq!(
            check_coinbase_name(&zero, MIN_OPERATOR_ROOM),
            Ok(()),
            "seed of zeroes gives {zero:?}"
        );
        assert_eq!(
            check_coinbase_name(&full, MIN_OPERATOR_ROOM),
            Ok(()),
            "seed of ones gives {full:?}"
        );
        assert_eq!(
            check_coinbase_name(&mixed, MIN_OPERATOR_ROOM),
            Ok(()),
            "mixed seed gives {mixed:?}"
        );
        assert_ne!(zero, full, "different seeds give different names");
    }

    /// A file that does not hold a usable name is replaced with one, and
    /// the unusable name is never written to the tag.
    #[test]
    fn a_file_holding_no_name_is_replaced() {
        let dir = tempdir().unwrap();
        let name_file = dir.path().join("operator_name");
        fs::write(&name_file, "Not A Name!").unwrap();

        let name = resolve_operator_name(None, &name_file, None);

        assert_ne!(name, "Not A Name!");
        assert_eq!(
            fs::read_to_string(&name_file).unwrap().trim(),
            name,
            "the file holds the name in use"
        );
        assert_eq!(resolve_operator_name(None, &name_file, None), name);
    }

    /// The name beside the store is made when its directory is missing,
    /// the way a store directory that a first start creates is.
    #[test]
    fn the_name_is_written_into_a_missing_directory() {
        let dir = tempdir().unwrap();
        let name_file = dir.path().join("data").join("operator_name");

        let name = resolve_operator_name(None, &name_file, None);

        assert_eq!(
            fs::read_to_string(&name_file).unwrap().trim(),
            name,
            "the directory is made and the name kept"
        );
    }

    /// The one invariant the injection point promises: a name the resolver
    /// fills in when `pool_signature` names none behaves exactly as the same
    /// name written in the config. Both build the tag through
    /// `coinbase_tag_for_node`, byte for byte, so nothing downstream can tell
    /// a generated operator from a configured one.
    #[tokio::test]
    async fn the_generated_name_gives_the_same_tag_as_a_configured_one() {
        let dir = tempdir().unwrap();
        let name_file = dir.path().join("operator_name");
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": {"subversion": "/Bitcoin Cash Node:29.2.1(EB32.0)/"},
                "error": null,
                "id": 0
            })))
            .mount(&mock_server)
            .await;
        let bitcoinrpc = BitcoinRpcConfig {
            url: mock_server.uri(),
            username: "p2pool".to_string(),
            password: "p2pool".to_string(),
        };

        // The node's path: the configured slot names none, so the resolver
        // fills it from the file beside the store and the tag is built from
        // the filled slot.
        let mut generated_stratum = StratumConfig::new_for_test_default();
        generated_stratum.pool_signature = Some(resolve_operator_name(
            generated_stratum.pool_signature.as_deref(),
            &name_file,
            None,
        ));
        let generated_tag = coinbase_tag_for_node(
            &generated_stratum.parse().unwrap(),
            &bitcoinrpc,
            test_share_chain_id(),
        )
        .await;

        // The operator's path: the very same name written in the config.
        let held_name = fs::read_to_string(&name_file).unwrap();
        let mut configured_stratum = StratumConfig::new_for_test_default();
        configured_stratum.pool_signature = Some(held_name.trim().to_string());
        let configured_tag = coinbase_tag_for_node(
            &configured_stratum.parse().unwrap(),
            &bitcoinrpc,
            test_share_chain_id(),
        )
        .await;

        assert_eq!(
            generated_tag.as_bytes(),
            configured_tag.as_bytes(),
            "the tag carries the name the same way however it was chosen"
        );
    }
}
