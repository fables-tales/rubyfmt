# Guard clauses must stay trailing so the pattern is still matched
case value
in Integer => n if n.positive?
  puts(n)
in String => s unless s.empty?
  puts(s)
end

# Long guards must not be converted to block form
case true
in {type: _, function: Hash => func} if func[:parameters].is_a?(Class) &&
  func[:parameters] < OpenAI::Internal::Type::BaseModel
end

# Guards on alternation and array patterns
case data
in {status: 200, body: [first, *rest]} if first && rest.any?
  puts(first)
in [1, 2, 3] unless data.frozen?
  puts("mutable")
end

# Multiline patterns with guards
case response
in {
    status: 200,
    body: {
        users: [first, *rest]
      }
  } if first
  puts(first)
end
