cases = {
  [M6, {a: [{a: []}]}] => [{yes: 6}, -> { _1 in {a: [M6]} }]
}

[M6, {a: [{a: []}]}] => [{yes: 6}, -> { _1 in {a: [M6]} }]

case value
in {a: [M6]}
  :matched
end

[{key: 1} => [{a: [M6]}], {other: 2} => [{a: [M6]}]]

{1 => -> { _1 in {a: [M6]} }}
